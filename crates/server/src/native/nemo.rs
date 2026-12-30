//! NemoChonk pour QEngine. Ses poids d'origine sont un modèle à part entière :
//! il se déplace et se supprime comme un GGUF, sans dépendre d'aucun.
use super::{CATALOG, FileSpec, LazyLock, version};
use crate::{
    state::{AppState, now},
    stores,
};
use enginex_hub::gguf::GgufMeta;
use std::collections::BTreeMap;

pub const REPO: &str = "mistralai/NemoChonk-Nano-95B-A7B-Preview";
pub const ARCH: &str = "nemochonk";
/// Dossier des poids dans chaque emplacement, inchangé depuis la première installation.
pub const DIR: &str = ".enginex-mistral5-001e8a39";
/// Écrit en dernier : sa présence dit que les autres fichiers sont entiers.
pub const MARKER: &str = "complete";
pub static FILES: LazyLock<Vec<FileSpec>> = LazyLock::new(|| {
    CATALOG["qengine"]
        .iter()
        .filter(|f| f.kind == "weights")
        .map(|f| FileSpec {
            name: f.file_name().into(),
            size: f.size,
            sha256: f.sha.clone(),
        })
        .collect()
});

pub fn meta() -> GgufMeta {
    GgufMeta {
        arch: ARCH.into(),
        name: Some("NemoChonk Nano 95B A7B Preview".into()),
        size_label: Some("95B-A7B".into()),
        context_length: Some(1048576),
        block_count: Some(40),
        embedding_length: Some(3072),
        expert_count: Some(512),
        expert_used_count: Some(10),
        has_chat_template: true,
        ..Default::default()
    }
}

/// Inscrit les poids installés parmi les modèles, une seule fois. Les presets
/// QEngine créés sur un GGUF les rejoignent avec leurs essais, qui portaient
/// déjà sur ces poids. Rend le modèle créé et le nombre de ces presets.
pub async fn adopt(state: &AppState) -> anyhow::Result<Option<(i64, u64)>> {
    // Suppression interrompue : la finir, pas la défaire.
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM models WHERE repo=?1) OR EXISTS(SELECT 1 FROM model_cleanup WHERE repo=?1)",
    )
    .bind(REPO)
    .fetch_one(state.db())
    .await?;
    if known {
        return Ok(None);
    }
    let Some(store) = stores::list(state.config())
        .into_iter()
        .find(|s| s.path.join(DIR).join(MARKER).is_file())
    else {
        return Ok(None);
    };
    let main = &FILES[0].name;
    let names: Vec<&str> = FILES.iter().map(|f| f.name.as_str()).chain([MARKER]).collect();
    // Triées comme dans la configuration d'un essai, comparée mot pour mot.
    let sha: BTreeMap<&str, &str> = FILES.iter().map(|f| (f.name.as_str(), f.sha256.as_str())).collect();
    let sha = serde_json::to_string(&sha)?;
    let size: u64 = FILES.iter().map(|f| f.size).sum();
    let mut tx = state.db().begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO models(repo,file,shards,size_bytes,sha256,meta,created_at,store) VALUES(?,?,?,?,?,?,?,?) RETURNING id",
    )
    .bind(REPO)
    .bind(main)
    .bind(serde_json::to_string(&names)?)
    .bind(size as i64)
    .bind(&sha)
    .bind(serde_json::to_string(&meta())?)
    .bind(now())
    .bind((!store.main).then(|| store.id()))
    .fetch_one(&mut *tx)
    .await?;
    let presets = sqlx::query(
        "UPDATE presets SET model_id=?1 WHERE external_engine='qengine' AND model_id IN \
         (SELECT id FROM models WHERE id<>?1 AND json_extract(meta,'$.arch')=?2)",
    )
    .bind(id)
    .bind(ARCH)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE engine_trials SET configuration=json_set(configuration,'$.repo',?,'$.file',?,'$.sha256',json(?)) \
         WHERE json_extract(configuration,'$.engine')='qengine' AND json_extract(configuration,'$.tag')=?",
    )
    .bind(REPO)
    .bind(main)
    .bind(&sha)
    .bind(version("qengine"))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!("NemoChonk de QEngine inscrit parmi les modèles, {presets} preset(s) rattaché(s)");
    Ok(Some((id, presets)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manifest_is_complete_and_confined() {
        assert_eq!(FILES.len(), 7);
        assert_eq!(FILES[0].name, "consolidated-00001-of-00004.safetensors");
        for f in FILES.iter() {
            assert!(!f.name.contains(['/', '\\']) && !f.name.starts_with('.') && f.name != MARKER);
            assert!(f.size > 0 && f.sha256.len() == 64);
        }
        assert!(super::super::owns(REPO, "tekken.json") && super::super::owns(REPO, MARKER));
        assert!(!super::super::owns(REPO, "../tekken.json") && !super::super::owns("autre/depot", MARKER));
        assert!(DIR.ends_with(&"001e8a39c5a0559a4da5683056bcc5547f0a2a18"[..8]));
    }
}
