//! NemoChonk sur deux cartes inégales. QEngine donne à chaque carte la même part
//! des experts : la plus petite, derrière le lien le plus étroit, fait attendre
//! l'autre. Cette bibliothèque, compilée depuis `packaging/qengine-nemo`, en confie
//! davantage à la première. Le moteur d'origine reste installé à côté.
use super::{CATALOG, FileSpec, client_for, home, unpack};
use crate::{error::ApiError, state::AppState, stores};
use enginex_hub::download;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

pub const PACKAGE: &str = "qengine-nemo-share";

fn name(rows: u16) -> String {
    format!("libqmistral5-{rows}.so")
}

/// Bibliothèque du partage demandé, téléchargée à sa première utilisation.
pub async fn library(s: &AppState, rows: u16) -> Result<PathBuf, ApiError> {
    let lib = home(s, PACKAGE).join(name(rows));
    if !lib.is_file() {
        fetch(s, rows)
            .await
            .map_err(|e| ApiError::Invalid(format!("Partage inégal des experts indisponible : {e:#}")))?;
    }
    Ok(lib)
}

async fn fetch(s: &AppState, rows: u16) -> anyhow::Result<()> {
    let archive = format!("{}.tar.gz", name(rows));
    let f = CATALOG[PACKAGE]
        .iter()
        .find(|f| f.file_name() == archive)
        .ok_or_else(|| anyhow::anyhow!("partage {rows} non publié"))?;
    let dir = home(s, PACKAGE);
    tokio::fs::create_dir_all(&dir).await?;
    stores::check_room(&dir, 8 * f.size)?;
    let stage = tempfile::tempdir_in(&dir)?;
    let part = stage.path().join("archive");
    let spec = FileSpec {
        name: archive,
        size: f.size,
        sha256: f.sha.clone(),
    };
    let (client, url) = client_for(f).await?;
    download::fetch(&client, &url, &part, &spec, &CancellationToken::new(), &|_| ()).await?;
    let kind = f.kind.clone();
    tokio::task::spawn_blocking(move || {
        unpack(&kind, &part, stage.path())?;
        std::fs::rename(stage.path().join(name(rows)), dir.join(name(rows)))?;
        anyhow::Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qengine::SHARES;
    /// Chaque partage proposé a sa bibliothèque dans le catalogue, et rien d'autre.
    #[test]
    fn every_share_is_published() {
        let files = &CATALOG[PACKAGE];
        assert_eq!(files.len(), SHARES.len());
        for rows in SHARES {
            let f = files.iter().find(|f| f.file_name() == format!("{}.tar.gz", name(rows)));
            assert!(f.is_some_and(|f| f.kind == "share"), "{rows}");
            assert!(super::super::destination("share", std::path::Path::new(&name(rows))).is_some());
        }
        for path in [
            "../libqmistral5-2560.so",
            "libqmistral5-2560.so.sh",
            "autre.so",
            "/libqmistral5-1.so",
        ] {
            assert!(
                super::super::destination("share", std::path::Path::new(path)).is_none(),
                "{path}"
            );
        }
    }
}
