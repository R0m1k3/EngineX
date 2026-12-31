//! Sessions : historique stocké par EngineX (éléments terminés, masqués),
//! routes `/api/sessions`, flux SSE vers l'UI.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path as UrlPath, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    attachments, bridge,
    error::{ApiError, ApiJson},
    outbox, presets, sandboxes, snapshots,
    state::{AppState, now},
    v1, verify, workspace,
};

#[derive(sqlx::FromRow, Clone, Debug)]
pub struct SessionRow {
    pub id: String,
    pub topic_id: i64,
    pub title: String,
    pub thread_id: Option<String>,
    pub approval: String,
    pub harness: String,
    pub archived: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub copy_branch: Option<String>,
    pub pending_note: Option<String>,
    pub pending_revert: Option<String>,
    pub undo_snap: Option<String>,
    /// Empreinte du bloc mémoire que l'agent a reçu en dernier (D2).
    pub memory_seen: Option<String>,
    /// Preset de la session ; `None` = preset par défaut.
    pub preset_id: Option<i64>,
    /// Effort de réflexion ; `None` = `medium` (budget du preset).
    pub effort: Option<String>,
    /// Dossier propre : `<topic>/sessions/<work_dir>` ; `None` = dossier du
    /// topic (anciennes sessions, topics git) ou copie séparée.
    pub work_dir: Option<String>,
}

/// Efforts proposés pour une session.
pub const EFFORTS: [&str; 4] = ["none", "low", "medium", "high"];

const COLS: &str = "id, topic_id, title, thread_id, approval, harness, archived, created_at, updated_at, copy_branch, \
                    pending_note, pending_revert, undo_snap, memory_seen, preset_id, effort, work_dir";
/// id, statut, erreur, usage, début, fin, origine, pre, post, modifications.
type TurnRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub const DEFAULT_TITLE: &str = "Nouvelle session";

pub async fn row(state: &AppState, id: &str) -> Result<SessionRow, ApiError> {
    sqlx::query_as(&format!("SELECT {COLS} FROM chat_sessions WHERE id = ?"))
        .bind(id)
        .fetch_optional(state.db())
        .await?
        .ok_or(ApiError::NotFound)
}

/// Quelqu'un lit-il l'écran de cette session ? Pas pour celles d'un agent, d'une
/// tâche planifiée ou d'un test : une question y resterait sans réponse.
pub async fn attended(state: &AppState, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM agent_runs WHERE session_id = ?1)
            AND NOT EXISTS (SELECT 1 FROM cron_runs WHERE session_id = ?1)
            AND NOT EXISTS (SELECT 1 FROM bench_cases WHERE session_id = ?1)",
    )
    .bind(id)
    .fetch_one(state.db())
    .await
}

/// Preset voulu par la session : le sien, sinon le preset par défaut.
pub async fn preset_for(state: &AppState, r: &SessionRow) -> Option<i64> {
    match r.preset_id {
        Some(p) => Some(p),
        None => presets::default_id(state).await.ok().flatten(),
    }
}

pub async fn approval_of(state: &AppState, id: &str) -> Result<String, ApiError> {
    Ok(row(state, id).await?.approval)
}

pub async fn item_count(state: &AppState, id: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM chat_items WHERE session_id = ?")
        .bind(id)
        .fetch_one(state.db())
        .await
}

/// Stocke un élément terminé (ignoré s'il l'est déjà) ; `true` si ajouté.
pub async fn store_item(
    state: &AppState,
    sid: &str,
    turn_id: Option<&str>,
    item_id: &str,
    kind: &str,
    data: &Value,
) -> Result<bool, sqlx::Error> {
    let r = sqlx::query(
        "INSERT INTO chat_items (session_id, turn_id, item_id, seq, kind, data) VALUES (?, ?, ?, \
         (SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_items WHERE session_id = ?), ?, ?) \
         ON CONFLICT(session_id, item_id) DO NOTHING",
    )
    .bind(sid)
    .bind(turn_id)
    .bind(item_id)
    .bind(sid)
    .bind(kind)
    .bind(data.to_string())
    .execute(state.db())
    .await?;
    Ok(r.rows_affected() == 1)
}

pub async fn set_item_turn(state: &AppState, sid: &str, item_id: &str, turn_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE chat_items SET turn_id = ? WHERE session_id = ? AND item_id = ?")
        .bind(turn_id)
        .bind(sid)
        .bind(item_id)
        .execute(state.db())
        .await
        .map(|_| ())
}

pub async fn insert_turn(
    state: &AppState,
    sid: &str,
    tid: &str,
    started: i64,
    origin: &str,
    snap_pre: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO chat_turns (id, session_id, status, started_at, origin, snap_pre) \
         VALUES (?, ?, 'inProgress', ?, ?, ?) ON CONFLICT(session_id, id) DO NOTHING",
    )
    .bind(tid)
    .bind(sid)
    .bind(started)
    .bind(origin)
    .bind(snap_pre)
    .execute(state.db())
    .await
    .map(|_| ())
}

/// Tour rattrapé (`thread/turns/list`) inconnu d'EngineX.
pub async fn insert_turn_status(state: &AppState, sid: &str, tid: &str, status: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO chat_turns (id, session_id, status, started_at, completed_at) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(session_id, id) DO NOTHING",
    )
    .bind(tid)
    .bind(sid)
    .bind(status)
    .bind(now())
    .bind(now())
    .execute(state.db())
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub async fn finish_turn(
    state: &AppState,
    sid: &str,
    tid: &str,
    started: i64,
    origin: &str,
    status: &str,
    error: Option<&str>,
    usage: Option<&Value>,
) -> Result<(), sqlx::Error> {
    // `origin` aussi à l'insertion : la fin du tour peut arriver avant
    // `insert_turn` (réponse à `turn/start` pas encore lue).
    sqlx::query(
        "INSERT INTO chat_turns (id, session_id, origin, status, error, usage, started_at, completed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(session_id, id) DO UPDATE SET status = excluded.status, \
         error = excluded.error, usage = excluded.usage, completed_at = excluded.completed_at",
    )
    .bind(tid)
    .bind(sid)
    .bind(origin)
    .bind(status)
    .bind(error)
    .bind(usage.map(Value::to_string))
    .bind(started)
    .bind(now())
    .execute(state.db())
    .await
    .map(|_| ())
}

/// Instantanés et modifications d'un tour (après son `post`).
pub async fn set_turn_snaps(
    state: &AppState,
    sid: &str,
    tid: &str,
    pre: Option<&str>,
    post: Option<&str>,
    changes: Option<&Value>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE chat_turns SET snap_pre = COALESCE(?, snap_pre), snap_post = ?, changes = ? \
         WHERE session_id = ? AND id = ?",
    )
    .bind(pre)
    .bind(post)
    .bind(changes.map(Value::to_string))
    .bind(sid)
    .bind(tid)
    .execute(state.db())
    .await
    .map(|_| ())
}

/// Colonne texte facultative de `chat_sessions` (`pending_note`,
/// `pending_revert`, `undo_snap`, `memory_seen`).
pub async fn set_session_field(state: &AppState, sid: &str, field: &str, v: Option<&str>) -> Result<(), sqlx::Error> {
    let col = match field {
        "pending_note" => "pending_note",
        "pending_revert" => "pending_revert",
        "undo_snap" => "undo_snap",
        "memory_seen" => "memory_seen",
        _ => return Ok(()),
    };
    sqlx::query(&format!("UPDATE chat_sessions SET {col} = ? WHERE id = ?"))
        .bind(v)
        .bind(sid)
        .execute(state.db())
        .await
        .map(|_| ())
}

/// Tours retirés par un retour de conversation (jamais restockés).
pub async fn reverted(state: &AppState, sid: &str) -> Result<std::collections::HashSet<String>, sqlx::Error> {
    let v: Vec<(String,)> = sqlx::query_as("SELECT turn_id FROM chat_reverted WHERE session_id = ?")
        .bind(sid)
        .fetch_all(state.db())
        .await?;
    Ok(v.into_iter().map(|(t,)| t).collect())
}

pub async fn set_thread(state: &AppState, sid: &str, thread: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE chat_sessions SET thread_id = ? WHERE id = ?")
        .bind(thread)
        .bind(sid)
        .execute(state.db())
        .await
        .map(|_| ())
}

pub async fn set_title(state: &AppState, sid: &str, title: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE chat_sessions SET title = ? WHERE id = ? AND title = ?")
        .bind(title)
        .bind(sid)
        .bind(DEFAULT_TITLE)
        .execute(state.db())
        .await
        .map(|_| ())
}

pub async fn touch(state: &AppState, sid: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE chat_sessions SET updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(sid)
        .execute(state.db())
        .await
        .map(|_| ())
}

fn session_json(state: &AppState, r: &SessionRow) -> Value {
    let running = state
        .0
        .hubs
        .lock()
        .expect("verrou")
        .get(&r.id)
        .is_some_and(|h| h.running());
    bridge::session_json(r, running)
}

// ---- Routes ----

#[derive(Deserialize)]
pub struct CreateBody {
    harness: Option<String>,
    topic_id: i64,
    approval: Option<String>,
    /// Copie séparée (topic dépôt git).
    #[serde(default)]
    copy: bool,
    /// Preset de la session (absent = preset par défaut).
    preset_id: Option<i64>,
}

fn check_approval(harness: &str, mode: &str) -> Result<(), ApiError> {
    match mode {
        "auto" => Ok(()),
        "prudent" if harness == "codex" => Ok(()),
        "prudent" => Err(ApiError::Invalid("Le mode prudent nécessite une session Codex.".into())),
        _ => Err(ApiError::BadRequest),
    }
}

pub async fn create(State(state): State<AppState>, ApiJson(b): ApiJson<CreateBody>) -> Result<Json<Value>, ApiError> {
    let topic = workspace::topic(&state, b.topic_id).await?;
    let approval = b.approval.unwrap_or_else(|| "auto".into());
    let (id, branch, work_dir) =
        create_bound_session(&state, &topic, b.preset_id, &approval, b.copy, None, b.harness).await?;
    Ok(Json(json!({ "id": id, "copy_branch": branch, "work_dir": work_dir })))
}

/// Crée une session (validation, copie séparée éventuelle, dossier propre,
/// ligne en base) : retourne (id, branche de la copie, nom du dossier propre).
pub async fn create_session(
    state: &AppState,
    topic: &crate::workspace::TopicInfo,
    preset_id: Option<i64>,
    approval: &str,
    copy: bool,
) -> Result<(String, Option<String>, Option<String>), ApiError> {
    create_bound_session(state, topic, preset_id, approval, copy, None, None).await
}

pub(crate) async fn create_bound_session(
    state: &AppState,
    topic: &crate::workspace::TopicInfo,
    preset_id: Option<i64>,
    approval: &str,
    copy: bool,
    test: Option<(i64, i64)>,
    choice: Option<String>,
) -> Result<(String, Option<String>, Option<String>), ApiError> {
    let harness = if test.is_some() {
        "codex".to_owned() // Le Tester suit le harnais figé dans bench_runs.
    } else if let Some(h) = choice {
        crate::bench::check_harness(&h)?;
        h
    } else {
        sandboxes::default_harness(state).await?
    };
    check_approval(&harness, approval)?;
    check_preset(state, preset_id).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let branch = if copy {
        Some(crate::copies::create(state, topic, &id).await?)
    } else {
        None
    };
    // Dossier propre, sauf copie séparée et topic dépôt git (la session y
    // travaille sur le dépôt lui-même).
    let work_dir = if branch.is_none() && !crate::copies::is_git(topic) {
        let name = snapshots::session_dir_name(&id, chrono::Local::now().format("%Y-%m-%d").to_string());
        std::fs::create_dir_all(snapshots::own_dir(&topic.dir, &name)).map_err(anyhow::Error::from)?;
        Some(name)
    } else {
        None
    };
    let t = now();
    let mut tx = state.db().begin().await?;
    sqlx::query(
        "INSERT INTO chat_sessions (id, topic_id, title, approval, created_at, updated_at, copy_branch, preset_id, work_dir, harness) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(topic.id)
    .bind(DEFAULT_TITLE)
    .bind(approval)
    .bind(t)
    .bind(t)
    .bind(&branch)
    .bind(preset_id)
    .bind(&work_dir)
    .bind(&harness)
    .execute(&mut *tx)
    .await?;
    if let Some((run, case)) = test {
        let n=sqlx::query("UPDATE bench_cases SET session_id=?,status='running',started_at=? WHERE id=? AND run_id=? AND status='pending' AND session_id IS NULL AND EXISTS (SELECT 1 FROM bench_runs WHERE id=? AND status='running')")
            .bind(&id).bind(t).bind(case).bind(run).bind(run).execute(&mut *tx).await?.rows_affected();
        if n != 1 || work_dir.is_none() {
            return Err(ApiError::Invalid("Rattachement au test impossible.".into()));
        }
    }
    tx.commit().await?;
    Ok((id, branch, work_dir))
}

#[derive(Deserialize)]
pub struct ListQuery {
    topic: Option<i64>,
    q: Option<String>,
    archived: Option<String>,
}

pub async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Result<Json<Value>, ApiError> {
    let archived = matches!(q.archived.as_deref(), Some("1" | "true"));
    let text = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let like = text.map(|s| format!("%{}%", s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")));
    // Messages : index FTS (débuts de mots, accents ignorés), tours de Michael seulement.
    let fts = text.and_then(|s| crate::recall::match_query(s, false));
    let in_items = if fts.is_some() {
        format!(
            " OR s.id IN (SELECT d.session_id FROM recall_fts f JOIN recall_docs d ON d.id = f.rowid \
             JOIN chat_items i ON i.session_id = d.session_id AND i.item_id = d.item_id \
             LEFT JOIN chat_turns tu ON tu.session_id = i.session_id AND tu.id = i.turn_id \
             WHERE recall_fts MATCH ? AND {})",
            crate::recall::VISIBLE
        )
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT {COLS} FROM chat_sessions s WHERE s.archived = ? AND (? IS NULL OR s.topic_id = ?) \
         AND (? IS NULL OR s.title LIKE ? ESCAPE '\\'{in_items}) \
         ORDER BY s.updated_at DESC, s.created_at DESC LIMIT 50"
    );
    let mut query = sqlx::query_as::<_, SessionRow>(&sql)
        .bind(archived as i64)
        .bind(q.topic)
        .bind(q.topic)
        .bind(&like)
        .bind(&like);
    if let Some(f) = &fts {
        query = query.bind(f);
    }
    let rows = query.fetch_all(state.db()).await?;
    let sessions: Vec<Value> = rows.iter().map(|r| session_json(&state, r)).collect();
    Ok(Json(json!({ "sessions": sessions })))
}

#[derive(Deserialize)]
pub struct GetQuery {
    before: Option<i64>,
    limit: Option<i64>,
}

pub async fn get(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<GetQuery>,
) -> Result<Json<Value>, ApiError> {
    let r = row(&state, &id).await?;
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    let before = q.before.unwrap_or(i64::MAX);
    let mut items: Vec<(Option<String>, String, i64, String, String)> = sqlx::query_as(
        "SELECT turn_id, item_id, seq, kind, data FROM chat_items WHERE session_id = ? AND seq < ? \
         ORDER BY seq DESC LIMIT ?",
    )
    .bind(&id)
    .bind(before)
    .bind(limit + 1)
    .fetch_all(state.db())
    .await?;
    let more = items.len() as i64 > limit;
    items.truncate(limit as usize);
    items.reverse();
    let ids = if items.is_empty() && q.before.is_none() {
        // Un ancien tour interrompu peut n’avoir encore produit aucun élément.
        serde_json::to_string(
            &sqlx::query_scalar::<_, String>(
                "SELECT id FROM chat_turns WHERE session_id=? ORDER BY rowid DESC LIMIT ?",
            )
            .bind(&id)
            .bind(limit)
            .fetch_all(state.db())
            .await?,
        )?
    } else {
        serde_json::to_string(&items.iter().filter_map(|x| x.0.as_ref()).collect::<Vec<_>>())?
    };
    let turns: Vec<TurnRow> = sqlx::query_as(
        "SELECT id, status, error, usage, started_at, completed_at, origin, snap_pre, snap_post, changes \
         FROM chat_turns WHERE session_id = ? AND id IN (SELECT value FROM json_each(?)) ORDER BY started_at, rowid",
    )
    .bind(&id)
    .bind(&ids)
    .fetch_all(state.db())
    .await?;
    let mut verifs = verify::by_turn(&state, &id, &ids).await?;
    let green: Option<String> = sqlx::query_scalar(
        "SELECT turn_id FROM verifications WHERE id=(SELECT id FROM verifications WHERE session_id=? AND status='passed' ORDER BY id DESC LIMIT 1) AND verified_sha IS NOT NULL",
    )
    .bind(&id)
    .fetch_optional(state.db())
    .await?;
    let turns: Vec<Value> = turns
        .into_iter()
        .map(|(tid, st, err, usage, s, c, origin, pre, post, changes)| {
            let v = verifs.remove(&tid).unwrap_or_default();
            json!({"id": tid, "status": st, "error": err,
                "usage": usage.and_then(|u| serde_json::from_str::<Value>(&u).ok()),
                "started_at": s, "completed_at": c, "origin": origin,
                "has_snapshot": pre.is_some(), "has_post": post.is_some(),
                "changes": changes.and_then(|c| serde_json::from_str::<Value>(&c).ok()),
                "verifications": v})
        })
        .collect();
    let items: Vec<Value> = items
        .into_iter()
        .map(|(tid, iid, seq, kind, data)| {
            json!({"turn_id": tid, "item_id": iid, "seq": seq, "kind": kind,
                "data": serde_json::from_str::<Value>(&data).unwrap_or(Value::Null)})
        })
        .collect();
    Ok(Json(
        json!({"session": session_json(&state, &r), "turns": turns, "items": items, "more": more,
        "green_turn": green}),
    ))
}

#[derive(Deserialize)]
pub struct PatchBody {
    title: Option<String>,
    approval: Option<String>,
    archived: Option<bool>,
    /// `null` = preset par défaut.
    #[serde(default, deserialize_with = "some")]
    preset_id: Option<Option<i64>>,
    /// `null` = `medium`.
    #[serde(default, deserialize_with = "some")]
    effort: Option<Option<String>>,
}

/// Champ présent (même `null`) → `Some`.
pub(crate) fn some<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Un profil de banc ne peut pas servir de moteur à une session.
pub(crate) async fn check_preset(state: &AppState, p: Option<i64>) -> Result<(), ApiError> {
    if let Some(id) = p {
        let row = presets::preset(state, id).await.map_err(|e| match e {
            ApiError::NotFound => ApiError::BadRequest,
            e => e,
        })?;
        crate::native::allowed(state, &row).await?;
    }
    Ok(())
}

pub async fn patch(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    ApiJson(b): ApiJson<PatchBody>,
) -> Result<Json<Value>, ApiError> {
    let session = row(&state, &id).await?;
    if let Some(a) = &b.approval {
        check_approval(&session.harness, a)?;
    }
    let title = b.title.as_deref().map(str::trim);
    if title.is_some_and(|t| t.is_empty() || t.chars().count() > 200)
        || b.effort
            .as_ref()
            .and_then(|v| v.as_deref())
            .is_some_and(|e| !EFFORTS.contains(&e))
    {
        return Err(ApiError::BadRequest);
    }
    if let Some(p) = b.preset_id {
        check_preset(&state, p).await?;
    }
    // Une seule écriture après validation. Pour le preset et l’effort, null
    // rétablit la valeur par défaut et un champ omis conserve le réglage.
    let changed = sqlx::query(
        "UPDATE chat_sessions SET title=coalesce(?,title), approval=coalesce(?,approval),
         preset_id=CASE WHEN ? THEN ? ELSE preset_id END,
         effort=CASE WHEN ? THEN ? ELSE effort END, archived=coalesce(?,archived) WHERE id=?",
    )
    .bind(title)
    .bind(b.approval)
    .bind(b.preset_id.is_some())
    .bind(b.preset_id.flatten())
    .bind(b.effort.is_some())
    .bind(b.effort.flatten())
    .bind(b.archived)
    .bind(&id)
    .execute(state.db())
    .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    if b.archived == Some(true) {
        bridge::hub(&state, &id).stop_conn(&state, "session archivée").await;
    }
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    // La suppression peut durer plus longtemps que la connexion HTTP.
    tokio::spawn(async move { remove(&state, &id).await })
        .await
        .map_err(anyhow::Error::from)??;
    Ok(Json(json!({ "ok": true })))
}

async fn remove_dir_if_present(path: &std::path::Path) -> Result<(), ApiError> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Sérialiser avec les messages et ne retirer la ligne qu'après nettoyage.
/// Une erreur de disque laisse ainsi la session visible pour réessayer.
pub(crate) async fn remove(state: &AppState, id: &str) -> Result<(), ApiError> {
    row(state, id).await?;
    let hub = bridge::hub(state, id);
    // Le navigateur reçoit turn_stored avant la fin de l'instantané.
    // Ne pas empêcher une vérification ou une correction de démarrer.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while hub.busy_or_settling() && !hub.busy() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _admission = hub.admission.lock().await;
    let r = row(state, id).await?;
    if hub.busy_or_settling() {
        return Err(ApiError::TurnInProgress);
    }
    let f = snapshots::folder(state, &r).await?;
    crate::deletions::phase(state, id, "stopping");
    state.0.previews.forget_session(id);
    state.0.browser.close(id).await;
    // La sandbox et les terminaux doivent cesser d'écrire avant le nettoyage.
    hub.stop_conn(state, "session supprimée").await;
    crate::deletions::phase(state, id, "cleaning");
    let mut _guard = None;
    if r.copy_branch.is_some() || r.work_dir.is_some() {
        _guard = Some(snapshots::lock(state, &f).await);
        if let Some(name) = r.work_dir {
            let topic = workspace::topic(state, r.topic_id).await?;
            crate::wsfiles::remove_session_folder(topic.dir, name).await?;
        }
        remove_dir_if_present(&f.snap).await?;
    } else if let Err(e) = snapshots::drop_refs(state, &f).await {
        tracing::warn!("refs de la session {id} : {e:#}");
    }
    remove_dir_if_present(&sandboxes::session_dir(state, id)).await?;
    sqlx::query("DELETE FROM chat_sessions WHERE id = ?")
        .bind(id)
        .execute(state.db())
        .await?;
    bridge::forget(state, id);
    Ok(())
}

#[derive(Default, Deserialize)]
pub struct TurnBody {
    client_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    attachments: Vec<String>,
    /// Message qui attendait (`outbox`) : il ne part que s'il est encore dans la file.
    #[serde(skip)]
    waited: bool,
}

impl TurnBody {
    pub(crate) fn waited(client_id: &str, text: &str, attachments: Vec<String>) -> Self {
        Self {
            client_id: Some(client_id.into()),
            text: text.into(),
            attachments,
            waited: true,
        }
    }

    /// Identifiant de l'envoi et texte, si la session peut recevoir ce message.
    pub(crate) fn check(&self, r: &SessionRow) -> Result<(String, String), ApiError> {
        let client = self
            .client_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if client.is_empty()
            || client.len() > 128
            || !client.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(ApiError::BadRequest);
        }
        if r.harness != "codex" && !self.attachments.is_empty() {
            return Err(ApiError::Invalid("Les images nécessitent une session Codex.".into()));
        }
        let text = self.text.trim();
        if (text.is_empty() && self.attachments.is_empty()) || text.len() > 256 * 1024 || self.attachments.len() > 10 {
            return Err(ApiError::BadRequest);
        }
        Ok((client, text.to_string()))
    }

    /// Pièces jointes, toutes déjà reçues par la session et lisibles par son modèle.
    pub(crate) async fn files(&self, state: &AppState, r: &SessionRow) -> Result<&[String], ApiError> {
        if self.attachments.iter().any(|a| !attachments::exists(state, &r.id, a)) {
            return Err(ApiError::BadRequest);
        }
        if !self.attachments.is_empty() {
            sees(state, preset_for(state, r).await.ok_or(ApiError::NoActivePreset)?).await?;
        }
        Ok(&self.attachments)
    }
}

/// Refus si le modèle du preset ne lit pas les images : Codex les enverrait quand
/// même, et le tour échouerait.
pub(crate) async fn sees(state: &AppState, preset: i64) -> Result<(), ApiError> {
    let p = v1::preset_info(state, preset)
        .await
        .map_err(|e| ApiError::Internal(anyhow::anyhow!(e.message)))?
        .ok_or(ApiError::NoActivePreset)?;
    if p.vision { Ok(()) } else { Err(ApiError::NoVision) }
}

/// Message de Michael tel que gardé dans la conversation.
pub(crate) fn user_message(id: &str, text: &str, files: &[String]) -> Value {
    json!({
        "type": "userMessage",
        "id": format!("ex-{}", uuid::Uuid::new_v4()),
        "text": text,
        "images": attachments::images(id, files),
    })
}

pub async fn post_turn(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    ApiJson(b): ApiJson<TurnBody>,
) -> Result<Response, ApiError> {
    // Une coupure de la réponse HTTP ne doit pas abandonner une admission en cours.
    let item = tokio::spawn(async move { admit(&state, &id, b, "user").await })
        .await
        .map_err(anyhow::Error::from)??;
    Ok((StatusCode::ACCEPTED, Json(json!({ "accepted": true,"item_id":item }))).into_response())
}

/// Bouton « Résumer » : Codex résume la conversation sans attendre le seuil.
/// Même file et mêmes contrôles qu'un message.
pub async fn compact(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Response, ApiError> {
    let r = row(&state, &id).await?;
    if r.harness != "codex" {
        return Err(ApiError::Invalid("Ce harnais ne garde pas de fil à résumer.".into()));
    }
    if r.thread_id.is_none() {
        return Err(ApiError::Invalid(
            "Rien à résumer : la conversation n’a pas commencé.".into(),
        ));
    }
    let b = TurnBody {
        text: "Résume la conversation.".into(),
        ..Default::default()
    };
    let item = tokio::spawn(async move { admit(&state, &id, b, "compact").await })
        .await
        .map_err(anyhow::Error::from)??;
    Ok((StatusCode::ACCEPTED, Json(json!({ "accepted": true, "item_id": item }))).into_response())
}

/// Lance un tour (message de Michael, ou consigne d'un cron) : contrôles,
/// place parmi les sandboxes, puis le tour tourne en tâche de fond.
pub async fn start_turn(
    state: &AppState,
    id: &str,
    text: &str,
    attachments: Vec<String>,
    origin: &'static str,
) -> Result<(), ApiError> {
    admit(
        state,
        id,
        TurnBody {
            text: text.into(),
            attachments,
            ..Default::default()
        },
        origin,
    )
    .await
    .map(|_| ())
}

pub(crate) async fn admit(state: &AppState, id: &str, b: TurnBody, origin: &'static str) -> Result<String, ApiError> {
    use sha2::{Digest, Sha256};
    let state = state.clone();
    let id = id.to_string();
    row(&state, &id).await?;
    let hub = bridge::hub(&state, &id);
    let _admission = hub.admission.lock().await;
    // Une suppression a pu se terminer pendant l'attente.
    let r = row(&state, &id).await?;
    let (client, text) = b.check(&r)?;
    if r.harness != "codex" {
        check_approval(&r.harness, &r.approval)?;
        if !matches!(origin, "user" | "verify") {
            return Err(ApiError::Invalid(
                "Cette automatisation nécessite une session Codex.".into(),
            ));
        }
    }
    let fingerprint = Sha256::digest(serde_json::to_vec(&(&text, &b.attachments))?).to_vec();
    if let Some((item, prior)) = sqlx::query_as::<_, (String, Vec<u8>)>(
        "SELECT item_id,fingerprint FROM turn_requests WHERE session_id=? AND client_id=?",
    )
    .bind(&id)
    .bind(&client)
    .fetch_optional(state.db())
    .await?
    {
        return if prior == fingerprint {
            Ok(item)
        } else {
            Err(ApiError::ChangedSince)
        };
    }
    if state.0.trial.load(std::sync::atomic::Ordering::SeqCst)
        || state.0.stop_pending.load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(ApiError::Busy);
    }
    // Pendant une vérification, l'écran envoie tout droit : ceux qui attendent passent avant.
    if origin == "user" && !b.waited && outbox::pending(&state, &id).await? {
        return Err(ApiError::TurnInProgress);
    }
    // Un tour de mémoire de fin de session cède la place au message de Michael.
    if hub.running() && !hub.preempt_memory_turn().await {
        return Err(ApiError::TurnInProgress);
    }
    if hub.verifying() {
        // Un message arrête la vérification, un résumé peut attendre.
        if origin == "compact" {
            return Err(ApiError::TurnInProgress);
        }
        hub.cancel_verify().await;
        for _ in 0..50 {
            if !hub.verifying() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    state.0.sandboxes.backend()?;
    // Moteur arrêté par Michael : rien ne se charge tout seul.
    presets::active_id(&state).await?.ok_or(ApiError::NoActivePreset)?;
    let want = preset_for(&state, &r).await.ok_or(ApiError::NoActivePreset)?;
    let chosen = presets::preset(&state, want).await?;
    crate::native::allowed(&state, &chosen).await?;
    // Autre preset que le chargé : la file le chargera. Sinon il doit être prêt.
    let engine = state.supervisor().state();
    if engine.preset_id() == Some(want) && v1::not_ready(&engine).is_some() {
        return Err(ApiError::EngineNotReady);
    }
    b.files(&state, &r).await?;
    if !hub.has_conn() {
        make_room(&state, &id).await?;
    }
    let mut user = user_message(&id, &state.masker().mask(&text), &b.attachments);
    if origin == "compact" {
        user["origin"] = json!(origin);
    }
    let item = user["id"].as_str().expect("identifiant").to_owned();
    let _admit = state.0.admissions.lock().await;
    if state.0.trial.load(std::sync::atomic::Ordering::SeqCst)
        || state.0.stop_pending.load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(ApiError::Busy);
    }
    if presets::preset(&state, want).await?.revision != chosen.revision {
        return Err(ApiError::ChangedSince);
    }
    presets::active_id(&state).await?.ok_or(ApiError::NoActivePreset)?;
    let mut tx = state.db().begin().await?;
    sqlx::query("INSERT INTO turn_requests(session_id,client_id,item_id,fingerprint,preset_id,origin,created_at) VALUES(?,?,?,?,?,?,?)")
        .bind(&id).bind(&client).bind(&item).bind(fingerprint).bind(want).bind(origin).bind(now()).execute(&mut *tx).await?;
    // Message qui attendait son tour : il quitte la file dans la même écriture.
    let left = sqlx::query("DELETE FROM outbox WHERE session_id=? AND client_id=?")
        .bind(&id)
        .bind(&client)
        .execute(&mut *tx)
        .await?;
    if b.waited && left.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    sqlx::query("INSERT INTO chat_items(session_id,item_id,seq,kind,data) VALUES(?1,?2,(SELECT COALESCE(MAX(seq),0)+1 FROM chat_items WHERE session_id=?1),'userMessage',?3)")
        .bind(&id).bind(&item).bind(user.to_string()).execute(&mut *tx).await?;
    tx.commit().await?;
    hub.begin_admitted(user, origin, want)?;
    tokio::spawn(hub.clone().run_turn(state.clone(), text, b.attachments));
    Ok(item)
}

/// Limite `sandbox.max` : la plus ancienne sandbox inactive est arrêtée,
/// sinon `too_many_sandboxes`.
pub(crate) async fn make_room(state: &AppState, for_id: &str) -> Result<(), ApiError> {
    let max = sandboxes::max_live(state).await as usize;
    let live: Vec<_> = bridge::hubs(state)
        .into_iter()
        .filter(|h| h.id != for_id && h.has_conn())
        .collect();
    if live.len() < max {
        return Ok(());
    }
    // Un tour de mémoire passe avant les sandboxes inactives : interrompu,
    // puis sa sandbox arrêtée.
    if let Some(h) = live.iter().find(|h| h.turn_origin() == Some("memory")) {
        tracing::info!("limite de sandboxes : tour de mémoire de {} interrompu", h.id);
        h.preempt_memory_turn().await;
        h.stop_conn(state, "place libérée pour une autre session").await;
        return Ok(());
    }
    let oldest = live
        .iter()
        .filter_map(|h| h.idle_for().map(|d| (d, h.clone())))
        .max_by_key(|(d, _)| *d);
    match oldest {
        Some((_, h)) => {
            tracing::info!("limite de sandboxes : {} arrêtée", h.id);
            h.stop_conn(state, "place libérée pour une autre session").await;
            Ok(())
        }
        None => Err(ApiError::TooManySandboxes),
    }
}

pub async fn interrupt(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    row(&state, &id).await?;
    let hub = bridge::hub(&state, &id);
    if hub.verifying() && !hub.running() {
        outbox::hold(&state, &hub, "interrupted").await;
        hub.cancel_verify().await;
        return Ok(Json(json!({ "ok": true })));
    }
    hub.interrupt().await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct AnswerBody {
    decision: Option<String>,
    answers: Option<Value>,
}

pub async fn answer(
    State(state): State<AppState>,
    UrlPath((id, rid)): UrlPath<(String, String)>,
    ApiJson(b): ApiJson<AnswerBody>,
) -> Result<Json<Value>, ApiError> {
    row(&state, &id).await?;
    let result = match (b.decision, b.answers) {
        (Some(d), None) if ["accept", "acceptForSession", "decline", "cancel"].contains(&d.as_str()) => {
            json!({ "decision": d })
        }
        (None, Some(a @ Value::Object(_))) => json!({ "answers": a }),
        _ => return Err(ApiError::BadRequest),
    };
    let hub = bridge::hub(&state, &id);
    // Une carte de compétences n'appartient à aucun tour : `cancel` y vaut un refus.
    let stop = result["decision"] == "cancel" && rid.starts_with("ex-") && !hub.is_skill_request(&rid);
    hub.answer(&state, &rid, result)?;
    // « Arrêter le tour » sur une demande d'accord d'EngineX : Codex n'en
    // sait rien, c'est à nous d'interrompre.
    if stop {
        let _ = hub.interrupt().await;
    }
    Ok(Json(json!({ "ok": true })))
}

fn sse(name: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

pub async fn events(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Response, ApiError> {
    row(&state, &id).await?;
    let hub = bridge::hub(&state, &id);
    let mut rx = hub.subscribe();
    let (tx, out) = mpsc::channel::<Result<Bytes, Infallible>>(256);
    let keepalive = state.config().timings.keepalive.max(Duration::from_millis(100));
    tokio::spawn(async move {
        let snapshot = |state: AppState, hub: std::sync::Arc<bridge::Hub>, id: String| async move {
            let s = row(&state, &id)
                .await
                .ok()
                .map(|r| session_json(&state, &r))
                .unwrap_or(Value::Null);
            let mut snap = hub.snapshot(s);
            snap["outbox"] = json!(outbox::list(&state, &hub).await);
            snap
        };
        let snap = snapshot(state.clone(), hub.clone(), id.clone()).await;
        if tx.send(Ok(sse("snapshot", &snap))).await.is_err() {
            return;
        }
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Ok(ev) => {
                        if tx.send(Ok(sse(ev.name, &ev.data))).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let snap = snapshot(state.clone(), hub.clone(), id.clone()).await;
                        if tx.send(Ok(sse("snapshot", &snap))).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Closed) => return,
                },
                _ = tokio::time::sleep(keepalive) => {
                    if tx.send(Ok(Bytes::from_static(b": ping\n\n"))).await.is_err() {
                        return;
                    }
                }
                _ = tx.closed() => return,
            }
        }
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(ReceiverStream::new(out)))
        .expect("réponse SSE"))
}

// ---- Instantanés et retours arrière ----

/// 409 `folder_busy` si un tour ou une vérification tourne dans une session
/// qui partage ce dossier de travail.
pub(crate) async fn ensure_folder_free(state: &AppState, f: &snapshots::Folder) -> Result<(), ApiError> {
    let want = std::fs::canonicalize(&f.work).unwrap_or_else(|_| f.work.clone());
    for h in bridge::hubs(state) {
        if !h.busy() {
            continue;
        }
        let Ok(r) = row(state, &h.id).await else { continue };
        let Ok(o) = snapshots::folder(state, &r).await else {
            continue;
        };
        if std::fs::canonicalize(&o.work).unwrap_or(o.work) == want {
            return Err(ApiError::FolderBusy);
        }
    }
    Ok(())
}

/// `(snap_pre, snap_post)` d'un tour.
async fn turn_snaps(state: &AppState, sid: &str, tid: &str) -> Result<(Option<String>, Option<String>), ApiError> {
    sqlx::query_as("SELECT snap_pre, snap_post FROM chat_turns WHERE session_id = ? AND id = ?")
        .bind(sid)
        .bind(tid)
        .fetch_optional(state.db())
        .await?
        .ok_or(ApiError::NotFound)
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::Internal(e)
}

#[derive(Deserialize)]
pub struct DiffQuery {
    path: String,
}

pub async fn turn_diff(
    State(state): State<AppState>,
    UrlPath((id, tid)): UrlPath<(String, String)>,
    Query(q): Query<DiffQuery>,
) -> Result<Json<Value>, ApiError> {
    let r = row(&state, &id).await?;
    if !snapshots::valid_rel(&q.path) {
        return Err(ApiError::BadRequest);
    }
    let (Some(pre), Some(post)) = turn_snaps(&state, &id, &tid).await? else {
        return Err(ApiError::NoSnapshot);
    };
    let f = snapshots::folder(&state, &r).await?;
    let (diff, truncated, binary) = snapshots::diff(&state, &f, &pre, &post, &q.path)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"diff": diff, "truncated": truncated, "binary": binary})))
}

#[derive(Deserialize)]
pub struct UndoFileBody {
    path: String,
    #[serde(default)]
    force: bool,
}

pub async fn undo_file(
    State(state): State<AppState>,
    UrlPath((id, tid)): UrlPath<(String, String)>,
    ApiJson(b): ApiJson<UndoFileBody>,
) -> Result<Json<Value>, ApiError> {
    let r = row(&state, &id).await?;
    if !snapshots::valid_rel(&b.path) {
        return Err(ApiError::BadRequest);
    }
    let (Some(pre), Some(post)) = turn_snaps(&state, &id, &tid).await? else {
        return Err(ApiError::NoSnapshot);
    };
    let f = snapshots::folder(&state, &r).await?;
    ensure_folder_free(&state, &f).await?;
    match snapshots::undo_file(&state, &f, &pre, &post, &b.path, b.force)
        .await
        .map_err(internal)?
    {
        snapshots::UndoFile::ChangedSince => Err(ApiError::ChangedSince),
        snapshots::UndoFile::Done(undo) => {
            set_session_field(&state, &id, "undo_snap", Some(&undo)).await?;
            emit_session(&state, &id).await;
            Ok(Json(json!({ "ok": true })))
        }
    }
}

/// Le détail de la session a changé (bandeau, note) : nouvel instantané SSE.
pub(crate) async fn emit_session(state: &AppState, id: &str) {
    if let Ok(r) = row(state, id).await {
        bridge::hub(state, id).emit_event("session", session_json(state, &r));
    }
}

/// Message de Michael d'un tour, suivi du texte de ceux glissés en cours de route.
async fn user_item(state: &AppState, sid: &str, tid: &str) -> Result<Option<Value>, ApiError> {
    let all: Vec<String> = sqlx::query_scalar(
        "SELECT data FROM chat_items WHERE session_id = ? AND turn_id = ? AND kind = 'userMessage' ORDER BY seq",
    )
    .bind(sid)
    .bind(tid)
    .fetch_all(state.db())
    .await?;
    let mut all = all.iter().filter_map(|d| serde_json::from_str::<Value>(d).ok());
    let Some(mut first) = all.next() else { return Ok(None) };
    let mut text = first["text"].as_str().unwrap_or("").to_string();
    for more in all {
        text.push_str("\n\n");
        text.push_str(more["text"].as_str().unwrap_or(""));
    }
    first["text"] = json!(text);
    Ok(Some(first))
}

fn note_for(user: Option<&Value>) -> String {
    let text: String = user
        .and_then(|u| u["text"].as_str())
        .unwrap_or("")
        .chars()
        .take(60)
        .collect();
    format!(
        "Note d'EngineX : les fichiers ont été remis dans l'état d'avant le message « {text} ». \
         Vérifie l'état actuel avant de continuer."
    )
}

#[derive(Deserialize)]
pub struct RevertBody {
    #[serde(default)]
    conversation: bool,
}

/// « Revenir avant ce message » : fichiers, et la conversation si demandé.
pub async fn revert(
    State(state): State<AppState>,
    UrlPath((id, tid)): UrlPath<(String, String)>,
    ApiJson(b): ApiJson<RevertBody>,
) -> Result<Json<Value>, ApiError> {
    let r = row(&state, &id).await?;
    let (pre, _) = turn_snaps(&state, &id, &tid).await?;
    let pre = pre.ok_or(ApiError::NoSnapshot)?;
    let f = snapshots::folder(&state, &r).await?;
    ensure_folder_free(&state, &f).await?;
    let undo = snapshots::restore_to(&state, &f, &pre).await.map_err(internal)?;
    set_session_field(&state, &id, "undo_snap", Some(&undo)).await?;
    let user = user_item(&state, &id, &tid).await?;
    if !b.conversation {
        set_session_field(&state, &id, "pending_note", Some(&note_for(user.as_ref()))).await?;
        emit_session(&state, &id).await;
        return Ok(Json(json!({"ok": true, "user": null})));
    }
    // Conversation : ce tour et les suivants quittent l'historique d'EngineX
    // tout de suite, et celui de Codex dès que possible.
    let started: i64 = sqlx::query_scalar("SELECT started_at FROM chat_turns WHERE session_id = ? AND id = ?")
        .bind(&id)
        .bind(&tid)
        .fetch_one(state.db())
        .await?;
    let first_seq: Option<i64> =
        sqlx::query_scalar("SELECT MIN(seq) FROM chat_items WHERE session_id = ? AND turn_id = ?")
            .bind(&id)
            .bind(&tid)
            .fetch_one(state.db())
            .await?;
    let first_seq = first_seq.unwrap_or(i64::MAX);
    let mut removed: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, started_at FROM chat_turns WHERE session_id = ? AND (started_at > ? OR id = ? OR id IN \
         (SELECT turn_id FROM chat_items WHERE session_id = ? AND seq >= ? AND turn_id IS NOT NULL))",
    )
    .bind(&id)
    .bind(started)
    .bind(&tid)
    .bind(&id)
    .bind(first_seq)
    .fetch_all(state.db())
    .await?;
    removed.sort_by_key(|(t, s)| (*s, t != &tid));
    let mut tx = state.db().begin().await?;
    for (t, _) in &removed {
        sqlx::query("INSERT INTO chat_reverted (session_id, turn_id) VALUES (?, ?) ON CONFLICT DO NOTHING")
            .bind(&id)
            .bind(t)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM chat_turns WHERE session_id = ? AND id = ?")
            .bind(&id)
            .bind(t)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM verifications WHERE session_id = ? AND turn_id = ?")
            .bind(&id)
            .bind(t)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM chat_items WHERE session_id = ? AND turn_id = ?")
            .bind(&id)
            .bind(t)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM chat_items WHERE session_id = ? AND seq >= ?")
        .bind(&id)
        .bind(first_seq)
        .execute(&mut *tx)
        .await?;
    // Un tour `ex-…` est inconnu de Codex : le premier tour retiré connu.
    let pending = removed.iter().map(|(t, _)| t).find(|t| !t.starts_with("ex-")).cloned();
    if let Some(p) = &pending {
        sqlx::query("UPDATE chat_sessions SET pending_revert = ? WHERE id = ? AND pending_revert IS NULL")
            .bind(p)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    let hub = bridge::hub(&state, &id);
    if pending.is_some() && hub.has_conn() {
        let st = state.clone();
        tokio::spawn(async move { hub.revert_now(&st).await });
    }
    emit_session(&state, &id).await;
    bridge::hub(&state, &id).emit_event("history", json!({ "reverted": tid }));
    Ok(Json(json!({"ok": true, "user": user})))
}

/// « Rétablir » : les fichiers d'avant le dernier retour arrière.
pub async fn restore_undo(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    let r = row(&state, &id).await?;
    let undo = r.undo_snap.clone().ok_or(ApiError::NoSnapshot)?;
    let f = snapshots::folder(&state, &r).await?;
    ensure_folder_free(&state, &f).await?;
    let before = snapshots::restore_to(&state, &f, &undo).await.map_err(internal)?;
    set_session_field(&state, &id, "undo_snap", Some(&before)).await?;
    emit_session(&state, &id).await;
    Ok(Json(json!({ "ok": true })))
}

/// « Revenir au dernier état vert » (fichiers seulement).
pub async fn restore_green(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    let r = row(&state, &id).await?;
    let (green,sha):(String,String)=sqlx::query_as("SELECT turn_id,verified_sha FROM verifications WHERE id=(SELECT id FROM verifications WHERE session_id=? AND status='passed' ORDER BY id DESC LIMIT 1) AND verified_sha IS NOT NULL")
        .bind(&id).fetch_optional(state.db()).await?.ok_or(ApiError::NoSnapshot)?;
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::NoSnapshot);
    }
    let f = snapshots::folder(&state, &r).await?;
    ensure_folder_free(&state, &f).await?;
    let undo = snapshots::restore_to(&state, &f, &sha).await.map_err(internal)?;
    set_session_field(&state, &id, "undo_snap", Some(&undo)).await?;
    let user = user_item(&state, &id, &green).await?;
    let note = note_for(user.as_ref()).replace(
        "dans l'état d'avant le message",
        "dans le dernier état vérifié (vert), celui d'après le message",
    );
    set_session_field(&state, &id, "pending_note", Some(&note)).await?;
    emit_session(&state, &id).await;
    Ok(Json(json!({ "ok": true })))
}
