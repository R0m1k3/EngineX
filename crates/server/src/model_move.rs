//! Déplacement d'un modèle vers un autre emplacement : copie en `.part` avec
//! sha256 vérifié, bascule en base, puis suppression de l'original. Une
//! erreur ou une annulation efface la copie et garde l'original.

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Json,
    extract::{Path as UrlPath, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{
    error::{ApiError, ApiJson},
    models::{self, ModelRow, model_path},
    state::AppState,
    stores::{self, Job},
    system::setting,
};

#[derive(Deserialize)]
pub struct MoveBody {
    store: String,
}

/// Modèle utilisé par le preset actif (principal ou brouillon) ?
pub(crate) async fn in_use(state: &AppState, id: i64) -> Result<bool, ApiError> {
    if state.0.trial.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(true);
    }
    if let Some(p) = crate::presets::running(state) {
        let opts: Value = serde_json::from_str(&p.settings)?;
        if p.model_id == id || opts.pointer("/spec/draft_model_id").and_then(Value::as_i64) == Some(id) {
            return Ok(true);
        }
    }
    let Some(active) = setting(state, "preset.active")
        .await?
        .and_then(|v| v.parse::<i64>().ok())
    else {
        return Ok(false);
    };
    let row: Option<(i64, String)> = sqlx::query_as("SELECT model_id, settings FROM presets WHERE id = ?")
        .bind(active)
        .fetch_optional(&state.0.db)
        .await?;
    let Some((model_id, settings)) = row else {
        return Ok(false);
    };
    let draft = serde_json::from_str::<Value>(&settings)
        .ok()
        .and_then(|v| v.pointer("/spec/draft_model_id").and_then(Value::as_i64));
    Ok(model_id == id || draft == Some(id))
}

pub async fn start(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    ApiJson(b): ApiJson<MoveBody>,
) -> Result<Json<Value>, ApiError> {
    let m = models::model(&state, id).await?;
    let reservation = state.0.downloads.reserve(&m.repo).await;
    let m = models::model(&state, id).await?;
    let cfg = state.config();
    let to = stores::db_value(cfg, &b.store)?;
    if to == m.store {
        return Err(ApiError::Invalid("Le modèle est déjà à cet emplacement.".into()));
    }
    let src = m.root(&state)?;
    let dst = stores::root(cfg, to.as_deref())?;
    let names = m.files()?;
    let mut total = 0u64;
    for n in &names {
        let p = model_path(&src, &m.repo, n)?;
        total += tokio::fs::metadata(&p)
            .await
            .map_err(|e| ApiError::Invalid(format!("{} : {e}", p.display())))?
            .len();
    }
    stores::check_room(&dst, total)?;
    let token = CancellationToken::new();
    // Place prise avant le contrôle d'usage : un lancement qui arrive entre
    // les deux voit déjà `moving`.
    state.0.stores.begin(Job {
        kind: "move",
        model_id: Some(id),
        to: Some(b.store.clone()),
        done_bytes: 0,
        total_bytes: total,
        token: token.clone(),
    })?;
    match in_use(&state, id).await {
        Ok(false) => {}
        Ok(true) => {
            state.0.stores.end();
            return Err(ApiError::ModelInUse);
        }
        Err(e) => {
            state.0.stores.end();
            return Err(e);
        }
    }
    let s = state.clone();
    tokio::spawn(async move {
        let res = run(&s, &m, &src, &dst, to.as_deref(), &token).await;
        s.0.stores.end();
        drop(reservation);
        let note = match res {
            Ok(()) => crate::feed::Note::new("download", "success", format!("Modèle déplacé : {}", m.file))
                .body(format!("Vers {}", dst.display())),
            Err(e) if token.is_cancelled() => {
                tracing::info!("déplacement de {} annulé : {e}", m.file);
                crate::feed::Note::new("download", "info", format!("Déplacement annulé : {}", m.file))
            }
            Err(e) => {
                tracing::warn!("déplacement de {} : {e:#}", m.file);
                crate::feed::Note::new("download", "error", format!("Déplacement en échec : {}", m.file))
                    .body(format!("{e:#}"))
            }
        };
        crate::feed::emit(&s, note.link("#models/local"));
    });
    Ok(Json(json!({ "ok": true, "total_bytes": total })))
}

pub async fn cancel(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    match state.0.stores.snapshot() {
        Some(j) if j.kind == "move" => {
            j.token.cancel();
            Ok(Json(json!({ "ok": true })))
        }
        _ => Err(ApiError::NotFound),
    }
}

fn part_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".move.part");
    PathBuf::from(s)
}

async fn run(
    state: &AppState,
    m: &ModelRow,
    src: &Path,
    dst: &Path,
    to: Option<&str>,
    token: &CancellationToken,
) -> anyhow::Result<()> {
    let names = m.files()?;
    let sha_json: String = sqlx::query_scalar("SELECT sha256 FROM models WHERE id = ?")
        .bind(m.id)
        .fetch_one(&state.0.db)
        .await?;
    let sha: HashMap<String, String> = serde_json::from_str(&sha_json).unwrap_or_default();
    let mut pairs = Vec::new();
    for n in &names {
        let from = model_path(src, &m.repo, n).map_err(|e| anyhow::anyhow!("{e}"))?;
        let dest = model_path(dst, &m.repo, n).map_err(|e| anyhow::anyhow!("{e}"))?;
        let want = sha.get(n).filter(|s| !s.is_empty()).cloned();
        pairs.push((from, dest, want));
    }
    let done = Arc::new(AtomicU64::new(0));
    let job = {
        let pairs = pairs.clone();
        let done = done.clone();
        let token = token.clone();
        tokio::task::spawn_blocking(move || copy_all(&pairs, &done, &token))
    };
    // Progression relevée pendant la copie.
    let watch = {
        let s = state.clone();
        let done = done.clone();
        tokio::spawn(async move {
            loop {
                s.0.stores.progress(done.load(Ordering::Relaxed));
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        })
    };
    let res = job.await;
    watch.abort();
    let parts: Vec<PathBuf> = pairs.iter().map(|(_, d, _)| part_of(d)).collect();
    let cleanup = || {
        for p in &parts {
            let _ = std::fs::remove_file(p);
        }
    };
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            cleanup();
            return Err(e);
        }
        Err(e) => {
            cleanup();
            return Err(e.into());
        }
    }
    if token.is_cancelled() {
        cleanup();
        anyhow::bail!("annulé");
    }
    for (_, dest, _) in &pairs {
        std::fs::rename(part_of(dest), dest)?;
    }
    let mut tx = state.db().begin().await?;
    let result = sqlx::query("UPDATE models SET store=? WHERE id=? AND store IS ?")
        .bind(to)
        .bind(m.id)
        .bind(&m.store)
        .execute(&mut *tx)
        .await?;
    anyhow::ensure!(result.rows_affected() == 1, "modèle modifié pendant la copie");
    models::retire(state, m, tx).await?;
    Ok(())
}

/// Copie chaque fichier en `.part`, haché au passage, synchronisé sur disque.
fn copy_all(
    pairs: &[(PathBuf, PathBuf, Option<String>)],
    done: &AtomicU64,
    token: &CancellationToken,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; 8 << 20];
    for (from, dest, want) in pairs {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut r = std::fs::File::open(from)?;
        let mut w = std::fs::File::create(part_of(dest))?;
        let mut h = Sha256::new();
        loop {
            if token.is_cancelled() {
                anyhow::bail!("annulé");
            }
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            w.write_all(&buf[..n])?;
            done.fetch_add(n as u64, Ordering::Relaxed);
        }
        w.sync_all()?;
        let hash = h.finalize();
        for path in [Some(part_of(dest)), dest.try_exists()?.then(|| dest.clone())]
            .into_iter()
            .flatten()
        {
            let mut verify = Sha256::new();
            let mut input = std::fs::File::open(&path)?;
            loop {
                anyhow::ensure!(!token.is_cancelled(), "annulé");
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                verify.update(&buf[..n]);
            }
            anyhow::ensure!(verify.finalize() == hash, "contenu différent pour {}", path.display());
        }
        if let Some(want) = want {
            let got: String = hash.iter().map(|x| format!("{x:02x}")).collect();
            if !got.eq_ignore_ascii_case(want) {
                anyhow::bail!("sha256 différent pour {} (fichier source abîmé ?)", from.display());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_checks_sha_and_cancels() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.gguf");
        std::fs::write(&a, b"hello").unwrap();
        let good = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".to_string();
        let b = d.path().join("x/b.gguf");
        let done = AtomicU64::new(0);
        let t = CancellationToken::new();
        copy_all(&[(a.clone(), b.clone(), Some(good))], &done, &t).unwrap();
        assert_eq!(std::fs::read(part_of(&b)).unwrap(), b"hello");
        assert_eq!(done.load(Ordering::Relaxed), 5);
        assert!(copy_all(&[(a.clone(), b.clone(), Some("00".into()))], &done, &t).is_err());
        t.cancel();
        assert!(copy_all(&[(a, b, None)], &done, &t).is_err());
    }
}
