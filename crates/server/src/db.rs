//! Base SQLite (WAL) et migrations embarquées.

use std::{path::Path, str::FromStr, time::Duration};

use sqlx::{
    Connection, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous},
};

pub async fn open(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    let url = format!("sqlite://{}", data_dir.join("enginex.db").display());
    let opts = SqliteConnectOptions::from_str(&url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        // Sûr en WAL (une coupure de courant perd au pire les dernières
        // écritures, jamais la base) ; un fsync de moins par écriture.
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new().max_connections(8).connect_with(opts).await?;
    let mut migrator = sqlx::migrate!("./migrations");
    // Une base migrée par une version plus récente reste ouverte (retour arrière).
    migrator.set_ignore_missing(true);
    backup_before_pending(&pool, data_dir, &migrator).await?;
    migrator.run(&pool).await?;
    let now = crate::state::now();
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT OR IGNORE INTO chat_turns(id,session_id,origin,status,error,started_at,completed_at) SELECT item_id,session_id,origin,'interrupted',CASE phase WHEN 'queued' THEN 'Interrompu avant envoi' ELSE 'Résultat à vérifier après redémarrage' END,created_at,? FROM turn_requests WHERE turn_id IS NULL AND phase IN ('queued','sending')").bind(now).execute(&mut *tx).await?;
    sqlx::query("UPDATE chat_items SET turn_id=item_id WHERE turn_id IS NULL AND (session_id,item_id) IN (SELECT session_id,item_id FROM turn_requests WHERE turn_id IS NULL)").execute(&mut *tx).await?;
    sqlx::query("UPDATE chat_turns SET error='Résultat à vérifier après redémarrage', status='interrupted', completed_at=? WHERE status='inProgress'").bind(now).execute(&mut *tx).await?;
    sqlx::query("UPDATE outbox SET held='restart' WHERE held IS NULL")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE cron_runs SET status='failed',ended_at=?,output='Interrompu par le redémarrage du serveur' WHERE status='running'").bind(now).execute(&mut *tx).await?;
    tx.commit().await?;
    for (id, rel, data) in
        sqlx::query_as::<_, (i64, String, String)>("SELECT id,path,content FROM memory_revisions WHERE pending=1")
            .fetch_all(&pool)
            .await?
    {
        let published = std::fs::read_to_string(data_dir.join("workspace/memory").join(rel)).is_ok_and(|s| s == data);
        sqlx::query(if published {
            "UPDATE memory_revisions SET pending=0 WHERE id=?"
        } else {
            "DELETE FROM memory_revisions WHERE id=?"
        })
        .bind(id)
        .execute(&pool)
        .await?;
    }
    // Page Tester : un run interrompu par un arrêt du serveur ne reprend pas.
    sqlx::query("UPDATE bench_cases SET status = 'failed', reason = 'serveur redémarré' WHERE status = 'running'")
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE bench_cases SET status = 'failed', reason = 'non lancé (serveur redémarré)' \
         WHERE status = 'pending' AND run_id IN (SELECT id FROM bench_runs WHERE status = 'running')",
    )
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE bench_runs SET status = 'stopped', finished_at = ? WHERE status = 'running'")
        .bind(crate::state::now())
        .execute(&pool)
        .await?;
    Ok(pool)
}

/// Copies gardées (`enginex.db.pre-NNNN`) : les plus récentes.
const BACKUPS_KEPT: usize = 3;

/// Copie cohérente de la base (WAL compris) avant d'appliquer des migrations
/// sur une base existante : `enginex.db.pre-NNNN`, NNNN = première migration
/// en attente. Une image plus ancienne refuse une base qui contient une
/// migration inconnue (mise à jour automatique ratée) : cette copie permet d'y
/// revenir.
async fn backup_before_pending(
    pool: &SqlitePool,
    data_dir: &Path,
    migrator: &sqlx::migrate::Migrator,
) -> anyhow::Result<()> {
    let has_table: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'")
            .fetch_one(pool)
            .await?;
    if has_table == 0 {
        return Ok(());
    }
    let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(pool)
        .await?;
    let Some(first) = migrator
        .iter()
        .map(|m| m.version)
        .filter(|v| !applied.contains(v))
        .min()
    else {
        return Ok(());
    };
    let dest = data_dir.join(format!("enginex.db.pre-{first:04}"));
    if dest.exists() {
        return Ok(());
    }
    backup(pool, &dest).await?;
    tracing::info!("copie de la base avant la migration {first} : {}", dest.display());
    // Les plus anciennes copies sont retirées.
    let mut copies: Vec<_> = std::fs::read_dir(data_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("enginex.db.pre-"))
        .map(|e| e.path())
        .collect();
    copies.sort();
    for old in copies.iter().rev().skip(BACKUPS_KEPT) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

pub(crate) async fn backup(pool: &SqlitePool, dest: &Path) -> anyhow::Result<()> {
    let dir = dest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("dossier de sauvegarde absent"))?;
    let tmp = tempfile::Builder::new()
        .prefix(".backup-")
        .tempfile_in(dir)?
        .into_temp_path();
    sqlx::query("VACUUM INTO ?")
        .bind(tmp.display().to_string())
        .execute(pool)
        .await?;
    check(&tmp).await?;
    std::fs::File::open(&tmp)?.sync_all()?;
    tmp.persist(dest)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// La base `file` s'ouvre et ses pages se tiennent.
pub(crate) async fn check(file: &Path) -> anyhow::Result<()> {
    let mut copy = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(file).read_only(true)).await?;
    let checks: Vec<String> = sqlx::query_scalar("PRAGMA quick_check").fetch_all(&mut copy).await?;
    copy.close().await?;
    anyhow::ensure!(checks == ["ok"], "copie SQLite invalide");
    Ok(())
}

/// Vérifie qu'EngineX est arrêté : sortir du mode WAL exige d'être seul sur la base, et la
/// laisse complète dans un seul fichier. Une base abîmée passe, puisqu'on la remplace.
pub(crate) async fn release(file: &Path) -> anyhow::Result<()> {
    if !file.exists() {
        return Ok(());
    }
    let alone = SqliteConnectOptions::new()
        .filename(file)
        .journal_mode(SqliteJournalMode::Delete)
        .busy_timeout(Duration::from_secs(2));
    match SqliteConnection::connect_with(&alone).await {
        Ok(c) => c.close().await?,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("5") => {
            anyhow::bail!("Arrêtez EngineX d'abord : il se sert de {}", file.display())
        }
        Err(e) => tracing::warn!("{} : {e}", file.display()),
    }
    Ok(())
}
