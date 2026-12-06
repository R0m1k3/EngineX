//! Releases `app-N` de GitHub : liste, choix, téléchargement vérifié dans `<data>/app/next`.

use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::state::AppState;

/// Nom de l'asset binaire (la somme : `<ASSET>.sha256`).
pub const ASSET: &str = "enginex-x86_64-linux-musl";
/// Taille maximale du binaire téléchargé.
const MAX_BYTES: u64 = 512 << 20;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Release {
    pub build: u64,
    pub revision: String,
    pub min_image_build: u64,
    pub asset_url: String,
    pub sha_url: String,
}

#[derive(Deserialize)]
pub(crate) struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

/// Valeur de `clé: valeur` dans le corps de la release (puces et backticks tolérés).
fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.lines().find_map(|l| {
        let l = l.trim().trim_start_matches(['-', '*', ' ']).trim_matches('`');
        let v = l.strip_prefix(key)?.strip_prefix(':')?;
        Some(v.trim().trim_matches('`').trim())
    })
}

impl GhRelease {
    fn to_release(&self) -> Option<Release> {
        let build: u64 = self.tag_name.strip_prefix("app-")?.parse().ok()?;
        let url = |name: &str| {
            self.assets
                .iter()
                .find(|a| a.name == name)
                .map(|a| a.browser_download_url.clone())
        };
        let body = self.body.as_deref().unwrap_or("");
        Some(Release {
            build,
            revision: field(body, "revision").unwrap_or("").to_string(),
            min_image_build: field(body, "min_image_build").and_then(|v| v.parse().ok()).unwrap_or(0),
            asset_url: url(ASSET)?,
            sha_url: url(&format!("{ASSET}.sha256"))?,
        })
    }
}

/// Plus haut `app-N` non brouillon, N > `own`, non écarté, assets présents.
pub(crate) fn pick(list: &[GhRelease], own: u64, skipped: &[u64]) -> Option<Release> {
    list.iter()
        .filter(|r| !r.draft)
        .filter_map(GhRelease::to_release)
        .filter(|r| r.build > own && !skipped.contains(&r.build))
        .max_by_key(|r| r.build)
}

pub(crate) async fn fetch(state: &AppState) -> Result<Vec<GhRelease>, String> {
    let c = state.config();
    let url = format!(
        "{}/repos/{}/releases?per_page=100",
        c.web.github_api.trim_end_matches('/'),
        c.app_repo
    );
    let res = state
        .0
        .http
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("GitHub injoignable : {e}"))?;
    res.json()
        .await
        .map_err(|e| format!("réponse de GitHub illisible : {e}"))
}

/// `next.part` : télécharge, compare la somme, rend exécutable, essaie `--version`.
pub(crate) async fn fetch_binary(state: &AppState, rel: &Release, part: &Path) -> Result<(), String> {
    let http = &state.0.http;
    let sums = http
        .get(&rel.sha_url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("somme SHA-256 introuvable : {e}"))?
        .text()
        .await
        .map_err(|e| format!("somme SHA-256 illisible : {e}"))?;
    let want = sums.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("somme SHA-256 publiée illisible".into());
    }
    let mut res = http
        .get(&rel.asset_url)
        .timeout(Duration::from_secs(30 * 60))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("téléchargement impossible : {e}"))?;
    let mut file = tokio::fs::File::create(part)
        .await
        .map_err(|e| format!("écriture de {} : {e}", part.display()))?;
    let (mut hasher, mut size) = (Sha256::new(), 0u64);
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("téléchargement coupé : {e}"))? {
        size += chunk.len() as u64;
        if size > MAX_BYTES {
            return Err("binaire trop gros : téléchargement refusé".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| format!("écriture : {e}"))?;
    }
    file.sync_all().await.map_err(|e| format!("écriture : {e}"))?;
    drop(file);
    let got: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        return Err(format!(
            "somme SHA-256 différente (attendue {want}, reçue {got}) : téléchargement refusé"
        ));
    }
    std::fs::set_permissions(part, std::fs::Permissions::from_mode(0o755)).map_err(|e| format!("chmod : {e}"))?;
    let out = version_of(part).await?;
    if !out.starts_with(&format!("enginex {} ", rel.build)) {
        return Err(format!(
            "le binaire téléchargé n'est pas le build {} (--version : « {} »)",
            rel.build,
            out.trim()
        ));
    }
    Ok(())
}

/// Sortie de `bin --version` (10 s au plus). Fichier encore ouvert en écriture par un
/// processus lancé en même temps (ETXTBSY) : nouvel essai.
async fn version_of(bin: &Path) -> Result<String, String> {
    for attempt in 0..20 {
        let run = tokio::process::Command::new(bin)
            .arg("--version")
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_secs(10), run).await {
            Err(_) => return Err("--version sans réponse en 10 s".into()),
            Ok(Err(e)) if e.raw_os_error() == Some(libc::ETXTBSY) && attempt < 19 => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(Err(e)) => return Err(format!("le binaire téléchargé ne se lance pas : {e}")),
            Ok(Ok(o)) => return Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        }
    }
    Err("le binaire téléchargé ne se lance pas".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(tag: &str, draft: bool, body: &str, assets: bool) -> GhRelease {
        let a = |n: &str| GhAsset {
            name: n.into(),
            browser_download_url: format!("https://x/{n}"),
        };
        GhRelease {
            tag_name: tag.into(),
            draft,
            body: Some(body.into()),
            assets: if assets {
                vec![a(ASSET), a(&format!("{ASSET}.sha256"))]
            } else {
                vec![a(ASSET)]
            },
        }
    }

    #[test]
    fn picks_highest_usable() {
        let l = vec![
            gh("app-3", false, "", true),
            gh("app-9", true, "", true),
            gh("app-8", false, "", false),
            gh("b1234", false, "", true),
            gh("app-6", false, "- revision: `abc`\nmin_image_build: 4", true),
            gh("app-7", false, "", true),
        ];
        let r = pick(&l, 2, &[7]).unwrap();
        assert_eq!((r.build, r.revision.as_str(), r.min_image_build), (6, "abc", 4));
        assert!(pick(&l, 6, &[7]).is_none());
    }
}
