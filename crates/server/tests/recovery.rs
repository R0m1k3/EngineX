//! Réouverture après coupure à deux frontières de l'envoi à Codex.
mod common;

#[tokio::test]
async fn requests_survive_two_restarts_without_replay() {
    let e = common::env().await;
    let sid = common::new_session(&e, "auto").await;
    for (n, phase) in [(1_i64, "queued"), (2, "sending")] {
        let item = format!("ex-{n}");
        sqlx::query("INSERT INTO turn_requests(session_id,client_id,item_id,fingerprint,preset_id,origin,created_at,phase) VALUES(?,?,?,x'00',1,'user',1,?)")
            .bind(&sid).bind(&item).bind(&item).bind(phase).execute(e.state.db()).await.unwrap();
        sqlx::query("INSERT INTO chat_items(session_id,item_id,seq,kind,data) VALUES(?,?,?,'userMessage','{}')")
            .bind(&sid)
            .bind(item)
            .bind(n)
            .execute(e.state.db())
            .await
            .unwrap();
    }
    let dir = e.dir.path().join("data");
    e.state.db().close().await;
    for _ in 0..2 {
        let pool = enginex_server::db::open(&dir).await.unwrap();
        let recovered:Vec<(String,String,String)> = sqlx::query_as(
            "SELECT r.phase,t.status,t.error FROM turn_requests r JOIN chat_turns t ON t.id=r.turn_id AND t.session_id=r.session_id ORDER BY r.item_id")
            .fetch_all(&pool).await.unwrap();
        assert_eq!(recovered.len(), 2);
        assert!(
            recovered
                .iter()
                .all(|(phase, status, _)| phase == "interrupted" && status == "interrupted")
        );
        assert!(recovered[0].2.contains("avant envoi"));
        assert!(recovered[1].2.contains("vérifier"));
        pool.close().await;
    }
}
