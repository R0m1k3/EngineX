//! Vérification après un tour : recette (`.enginex/verify.toml` ou détectée),
//! étapes lancées dans la sandbox par `command/exec` (mode tamponné), badge
//! par tour, tours de correction automatiques bornés par `verify.max_fixes`.

use std::{path::Path, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{Path as UrlPath, State},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    bridge::{self, Hub},
    error::ApiError,
    files, sessions, snapshots,
    state::{AppState, now},
    system::setting,
};

/// Travail refait le plus souvent par un agent : mêmes tests relancés, fichiers
/// relus, scripts en double. Sur huit essais publiés, ces règles et quatre autres
/// baissent le coût d'une tâche de 11 à 41 % dans cinq cas (arXiv 2609.30725).
macro_rules! work_rules {
    () => {
        "Ne refais pas un travail déjà fait. Envoie toute la sortie d'un test ou d'une compilation dans un fichier \
(`npm test > /tmp/test.log 2>&1; echo $?`), puis lis-y ce qu'il te faut avec grep ou tail, sans relancer la commande. \
Avant de relire un fichier ou de refaire une recherche, sers-toi de ce qui est encore dans le fil. Garde un seul \
script par besoin : corrige-le au lieu d'en créer une variante."
    };
}

/// Les mêmes pour Codex, mini-SWE-agent et OpenHands.
pub const WORK_RULES: &str = work_rules!();

pub const DEVELOPER_INSTRUCTIONS: &str = concat!(
    "Après chaque tour qui modifie des fichiers, EngineX lance la \
vérification décrite dans `.enginex/verify.toml` (ou une recette détectée) et te renvoie les échecs. Écris \
ou adapte les tests du code que tu modifies et lance-les avant de dire que c'est fini. Tu peux créer ou \
modifier `.enginex/verify.toml` (format : [[step]] name, run, timeout). Gros \
programme : découpe-le en plusieurs fichiers de 400 lignes au plus (HTML, CSS, un module JS par fonction…), et \
écris chaque fichier EN ENTIER en une seule commande. Pour changer une partie d'un fichier existant, ne le \
réécris pas : `apply_patch` est une commande du terminal, à lancer avec exec_command \
(`apply_patch <<'PATCH'`). Ne rédige jamais le code ni le contenu d'un fichier dans \
ta réflexion : écris-le directement avec tes outils. Ne relis pas un fichier que tu viens d'écrire ; pour en \
vérifier une partie, utilise wc -l, grep -n ou sed -n 'a,bp' par tranches de 200 lignes. Dans le fil, EngineX \
résume les écritures passées (`enginex_resume`) : le fichier est bien écrit en entier, ne le réécris pas et ne \
recopie jamais ce résumé. Un message sans appel d'outil termine ton tour : quand tu annonces une action, lance-la \
dans le même message. ",
    work_rules!()
);

/// Ajouté quand quelqu'un peut répondre (`sessions::attended`).
pub const ASK_INSTRUCTIONS: &str = "Si un choix appartient à Michael et change ton travail, et que ni sa demande ni le \
dossier n'y répondent, pose-lui la question avec l'outil request_user_input : une seule question, deux ou trois \
réponses possibles. Sinon, choisis toi-même et dis-le.";

pub const RECIPE: &str = ".enginex/verify.toml";
const RECIPE_MAX: usize = 64 * 1024;
const MAX_STEPS: usize = 20;
const OUTPUT_LINES: usize = 200;
const OUTPUT_BYTES: usize = 16 * 1024;
const OUTPUT_CAP: u64 = 1024 * 1024;

fn default_timeout() -> u64 {
    600
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Step {
    pub name: String,
    pub run: String,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

#[derive(Deserialize)]
struct RecipeFile {
    #[serde(default)]
    step: Vec<Step>,
}

#[derive(Debug, PartialEq)]
pub enum Recipe {
    File(Vec<Step>),
    Detected(Vec<Step>),
    None,
    Invalid(String),
}

/// Lit et valide un `verify.toml`.
pub fn parse(text: &str) -> Result<Vec<Step>, String> {
    let f: RecipeFile = toml::from_str(text).map_err(|e| e.to_string())?;
    if f.step.is_empty() {
        return Err("aucune étape [[step]]".into());
    }
    if f.step.len() > MAX_STEPS {
        return Err(format!("{MAX_STEPS} étapes au plus"));
    }
    for s in &f.step {
        if s.name.trim().is_empty() || s.run.trim().is_empty() {
            return Err("chaque étape a un `name` et un `run`".into());
        }
        if !(10..=3600).contains(&s.timeout) {
            return Err(format!("étape « {} » : timeout entre 10 et 3600 s", s.name));
        }
    }
    Ok(f.step)
}

fn step(name: &str, run: &str) -> Step {
    Step {
        name: name.into(),
        run: run.into(),
        timeout: default_timeout(),
    }
}

/// Recette détectée à la racine du dossier de travail.
pub fn detect(work: &Path) -> Vec<Step> {
    let has = |p: &str| files::kind_beneath(work, p).is_some();
    let mut out = Vec::new();
    if let Some(pkg) =
        files::read_beneath(work, "package.json", RECIPE_MAX).and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    {
        let (pm, install) = if has("pnpm-lock.yaml") {
            ("corepack pnpm", "corepack pnpm install --frozen-lockfile")
        } else if has("yarn.lock") {
            ("corepack yarn", "corepack yarn install --frozen-lockfile")
        } else if has("package-lock.json") {
            ("npm", "npm ci")
        } else {
            ("npm", "npm install")
        };
        if !has("node_modules") {
            out.push(step("installation", install));
        }
        for script in ["lint", "build", "test"] {
            let Some(cmd) = pkg["scripts"][script].as_str() else {
                continue;
            };
            if script == "test" && cmd.contains("no test specified") {
                continue;
            }
            out.push(step(script, &format!("{pm} run {script}")));
        }
    }
    if has("Cargo.toml") {
        out.push(step("cargo build", "cargo build --all-targets"));
        out.push(step("cargo test", "cargo test"));
    }
    if has("go.mod") {
        out.push(step("go build", "go build ./..."));
        out.push(step("go test", "go test ./..."));
    }
    if files::read_beneath(work, "pyproject.toml", RECIPE_MAX)
        .is_some_and(|b| String::from_utf8_lossy(&b).contains("pytest"))
    {
        out.push(step("pytest", "uv run pytest -q"));
    }
    out
}

pub fn load(work: &Path) -> Recipe {
    if let Some(b) = files::read_beneath(work, RECIPE, RECIPE_MAX + 1) {
        if b.len() > RECIPE_MAX {
            return Recipe::Invalid("verify.toml : 64 Kio au plus".into());
        }
        return match parse(&String::from_utf8_lossy(&b)) {
            Ok(s) => Recipe::File(s),
            Err(e) => Recipe::Invalid(format!("verify.toml : {e}")),
        };
    }
    let d = detect(work);
    if d.is_empty() {
        Recipe::None
    } else {
        Recipe::Detected(d)
    }
}

pub async fn enabled(state: &AppState) -> bool {
    setting(state, "verify.enabled").await.ok().flatten().as_deref() != Some("0")
}

pub async fn max_fixes(state: &AppState) -> i64 {
    crate::sandboxes::setting_num(state, "verify.max_fixes", 3, 0, 10).await
}

/// Fin de `s` : `lines` dernières lignes, `bytes` derniers octets au plus.
fn tail_output(s: &str) -> String {
    let t = enginex_sandbox::tail(s, OUTPUT_LINES);
    if t.len() <= OUTPUT_BYTES {
        return t;
    }
    let mut cut = t.len() - OUTPUT_BYTES;
    while !t.is_char_boundary(cut) {
        cut += 1;
    }
    t[cut..].to_string()
}

/// Fin d'un tour en tâche de fond : instantané d'après, puis vérification.
/// Fonction simple (future en boîte) : coupe le cycle de types pont →
/// vérification → tour de correction → pont.
pub fn spawn_after_turn(
    state: AppState,
    hub: Arc<Hub>,
    tid: String,
    status: String,
    origin: &'static str,
    pre: Option<String>,
) {
    /// Rend `busy()` à la fin, même sur une panique.
    struct Settle(Arc<Hub>);
    impl Drop for Settle {
        fn drop(&mut self) {
            self.0.settled();
        }
    }
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> = Box::pin(async move {
        {
            let _settle = Settle(hub.clone());
            let changes = match &pre {
                Some(p) => hub.post_snapshot(&state, &tid, p).await,
                None => None,
            };
            after_turn(&state, &hub, &tid, &status, origin, changes.as_ref()).await;
            // Avant de rendre la session libre : pas de trou entre deux messages.
            crate::outbox::next(&state, &hub).await;
        }
        // Message arrivé entre les deux.
        crate::outbox::wake(&state, &hub).await;
    });
    tokio::spawn(fut);
}

/// Après `turn/completed` : vérification si activée, s'il y a une recette,
/// et si le tour a changé des fichiers ou est un tour de correction ; puis,
/// si rien n'est rouge, le tour d'essai de l'app quand il est dû.
pub async fn after_turn(
    state: &AppState,
    hub: &Arc<Hub>,
    tid: &str,
    status: &str,
    origin: &str,
    changes: Option<&Value>,
) {
    // Pas de vérification après la mise à jour de la mémoire ou un résumé.
    if matches!(origin, "memory" | "compact" | "bench") {
        return;
    }
    if status != "completed" {
        return;
    }
    let paths: Vec<String> = changes
        .and_then(|c| c["files"].as_array())
        .into_iter()
        .flatten()
        .filter(|f| f["status"] != "D")
        .filter_map(|f| f["path"].as_str().map(str::to_string))
        .collect();
    let changed = changes
        .and_then(|c| c["files"].as_array())
        .is_some_and(|f| !f.is_empty());
    let ui = !paths.is_empty() && ui_changed_in(state, hub, paths).await;
    // Un tour d'essai qui n'a rien modifié ne relance pas le build et les tests.
    let app_turn = hub.app_turn_done(ui);
    let mut end = VerifyEnd::Clear;
    if enabled(state).await && (changed || (origin == "verify" && !app_turn)) {
        end = run(state, hub, tid).await;
    }
    if end == VerifyEnd::Clear
        && crate::sessions::row(state, &hub.id)
            .await
            .is_ok_and(|s| s.harness == "codex")
    {
        app_check(state, hub).await;
    }
}

/// Issue d'une vérification, pour la suite du tour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyEnd {
    /// Verte, sans recette, ou pas lancée : rien n'empêche la suite.
    Clear,
    /// Un tour de correction est parti.
    Fix,
    /// Rouge sans correction possible, ou annulée.
    Red,
}

// ---- Essai de l'app au navigateur ----

pub const APP_CHECK_KEY: &str = "verify.app_check";

/// Consigne ajoutée aux instructions du fil quand le navigateur est là.
pub const APP_INSTRUCTIONS: &str = "App ou site web : essaie-la toi-même avant de dire que c'est fini. 1) Lance-la dans la sandbox, seule dans sa commande et sans `&` ni nohup (`npm run dev`, ou `python3 -m http.server 8000` pour des fichiers statiques) : exec_command te rend la main (yield_time_ms 2000 suffit) et elle reste lancée d'un tour à l'autre. Avec `&`, elle s'arrête en même temps que la commande. 2) Ouvre-la avec mcp__enginex__browser_open sur http://localhost:<port> : tu reçois ses éléments numérotés, son texte visible, les erreurs de la console et, si tu vois les images, une capture. 3) Utilise-la comme Michael le ferait : browser_click, browser_type, browser_key sur ce que tu viens de coder, et browser_screenshot, si tu as cet outil, pour juger le rendu. 4) Corrige ce qui ne marche pas ou s'affiche mal, puis recontrôle. Termine en disant ce que tu as essayé et ce que tu as vu.";

const UI_EXT: [&str; 18] = [
    "html", "htm", "css", "scss", "sass", "less", "jsx", "tsx", "vue", "svelte", "astro", "php", "ejs", "hbs", "pug",
    "erb", "j2", "twig",
];
const SCRIPT_EXT: [&str; 4] = ["js", "mjs", "cjs", "ts"];
const INDEX_DIRS: [&str; 6] = ["", "public", "src", "static", "app", "www"];

/// Des fichiers d'interface parmi `paths` (chemins relatifs au dossier de
/// travail) : pages, styles, composants ; les scripts seulement si
/// `has_index` (le dossier a une page `index.html`). Tests et dossiers
/// générés ignorés.
pub fn ui_changed(paths: &[String], has_index: bool) -> bool {
    paths.iter().any(|p| {
        let low = p.to_ascii_lowercase();
        let skipped = low.split('/').any(|part| {
            matches!(
                part,
                "node_modules" | "dist" | "build" | "target" | ".enginex" | "coverage"
            )
        }) || low.contains(".test.")
            || low.contains(".spec.");
        if skipped {
            return false;
        }
        let ext = low.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        UI_EXT.contains(&ext) || (has_index && SCRIPT_EXT.contains(&ext))
    })
}

async fn ui_changed_in(state: &AppState, hub: &Arc<Hub>, paths: Vec<String>) -> bool {
    let Ok(row) = sessions::row(state, &hub.id).await else {
        return false;
    };
    let Ok(folder) = snapshots::folder(state, &row).await else {
        return false;
    };
    let work = folder.work.clone();
    tokio::task::spawn_blocking(move || {
        let has_index = INDEX_DIRS.iter().any(|d| work.join(d).join("index.html").is_file());
        ui_changed(&paths, has_index)
    })
    .await
    .unwrap_or(false)
}

pub async fn app_check_enabled(state: &AppState) -> bool {
    setting(state, APP_CHECK_KEY).await.ok().flatten().as_deref() != Some("0")
}

/// Message du tour d'essai ; `ports` : ceux qui écoutent dans la sandbox.
pub fn app_check_message(ports: &[u16]) -> String {
    let running = if ports.is_empty() {
        "Rien n'écoute dans la sandbox : lance d'abord l'app, seule dans sa commande et sans `&`.".to_string()
    } else {
        let l: Vec<String> = ports.iter().map(u16::to_string).collect();
        format!("Ports ouverts dans la sandbox : {}.", l.join(", "))
    };
    format!(
        "Essai de l'app (demandé par EngineX) : tu as modifié l'interface sans l'ouvrir dans le navigateur. {running}\n         Ouvre-la avec mcp__enginex__browser_open sur http://localhost:<port>, lis le texte et les erreurs de la          console, regarde le rendu (browser_screenshot si tu vois les images), puis utilise ce que tu viens de coder          (browser_click, browser_type). Corrige ce qui ne marche pas ou s'affiche mal et recontrôle. Termine en disant          ce que tu as essayé et vu. Si ce changement ne se voit pas dans un navigateur, dis-le en une phrase sans          rien lancer."
    )
}

/// Lance le tour d'essai s'il est dû (interface changée sans que l'agent ait
/// ouvert l'app, un seul par message de Michael).
async fn app_check(state: &AppState, hub: &Arc<Hub>) {
    if !hub.app_check_due() || !state.0.browser.enabled() || !app_check_enabled(state).await {
        return;
    }
    let ports = match hub.preview_target() {
        Some((fwd, token)) => enginex_sandbox::fwd::list(fwd.as_deref(), &token)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let text = app_check_message(&ports);
    let user = json!({
        "type": "userMessage",
        "id": format!("ex-{}", uuid::Uuid::new_v4()),
        "text": text,
        "images": [],
        "origin": "verify",
    });
    if hub.begin(user, "verify").is_ok() {
        hub.app_check_started();
        tokio::spawn(hub.clone().run_turn(state.clone(), text, Vec::new()));
    }
}

/// Une vérification du tour `tid` (puis, sur échec, un tour de correction
/// si le compte le permet).
pub async fn run(state: &AppState, hub: &Arc<Hub>, tid: &str) -> VerifyEnd {
    let Ok(row) = sessions::row(state, &hub.id).await else {
        return VerifyEnd::Red;
    };
    let Ok(folder) = snapshots::folder(state, &row).await else {
        return VerifyEnd::Red;
    };
    let recipe = {
        let w = folder.work.clone();
        tokio::task::spawn_blocking(move || load(&w))
            .await
            .unwrap_or(Recipe::None)
    };
    let steps = match recipe {
        Recipe::None => {
            hub.emit_event("verify", json!({"turn_id": tid, "status": "none"}));
            return VerifyEnd::Clear;
        }
        Recipe::Invalid(e) => {
            if hub.verify_begin(tid) {
                let fixes = hub.fixes_done();
                let id = insert(state, &hub.id, tid, fixes + 1, "error", &json!([{"error": e}])).await;
                emit(state, hub, tid, id, "error", fixes + 1, &json!([{"error": e}])).await;
                hub.verify_end();
            }
            return VerifyEnd::Red;
        }
        Recipe::File(s) | Recipe::Detected(s) => s,
    };
    // Un retour arrière en cours sur ce dossier finit d'abord.
    drop(snapshots::lock(state, &folder).await);
    if !hub.verify_begin(tid) {
        return VerifyEnd::Red;
    }
    let attempt = hub.fixes_done() + 1;
    let id = insert(state, &hub.id, tid, attempt, "running", &json!([])).await;
    emit(state, hub, tid, id, "running", attempt, &json!([])).await;
    let before = snapshots::snapshot(state, &folder, "avant vérification", Default::default()).await;
    let (status, results) = match hub.ready(state).await {
        Err(e) => ("error", vec![json!({"error": e})]),
        Ok((client, cwd)) => run_steps(state, hub, &client, &cwd, &steps, tid, id, attempt).await,
    };
    let results = Value::Array(results);
    let mut verified = None;
    if status == "passed"
        && let Ok(before) = before
    {
        let options = snapshots::SnapOpts {
            base: Some(before.sha.clone()),
            ..Default::default()
        };
        if let Ok(after) = snapshots::snapshot(state, &folder, "après vérification", options).await
            && after
                .changes
                .is_some_and(|c| c["files"] == json!([]) && c["truncated"] == false)
            && snapshots::set_ref(state, &folder, &snapshots::green_ref(&hub.id), &before.sha)
                .await
                .is_ok()
        {
            verified = Some(before.sha);
        } else {
            tracing::warn!("Vérification {id} réussie sans révision restaurable");
        }
    }
    if let Some(sha) = verified {
        let _ = sqlx::query("UPDATE verifications SET verified_sha=? WHERE id=? AND status='running'")
            .bind(sha)
            .bind(id)
            .execute(state.db())
            .await;
    }
    finish(state, id, status, &results).await;
    hub.verify_end();
    hub.record(state);
    emit(state, hub, tid, id, status, attempt, &results).await;
    if matches!(status, "failed" | "error") && i64::from(hub.fixes_done()) >= max_fixes(state).await {
        // Plus de correction automatique : Michael doit regarder.
        let title = crate::sessions::row(state, &hub.id)
            .await
            .map(|r| r.title)
            .unwrap_or_else(|_| "session".into());
        crate::feed::emit(
            state,
            crate::feed::Note::new("verify", "warning", format!("« {title} » : vérification rouge"))
                .body(format!(
                    "Échec après {} correction(s) automatique(s).",
                    hub.fixes_done()
                ))
                .link(format!("#sessions/{}", hub.id))
                .important(true),
        );
    }
    if status == "failed" && i64::from(hub.fixes_done()) < max_fixes(state).await {
        let fixes = hub.fixes_done() + 1;
        let max = max_fixes(state).await;
        let text = fix_message(&results, attempt, fixes, max);
        let user = json!({
            "type": "userMessage",
            "id": format!("ex-{}", uuid::Uuid::new_v4()),
            "text": state.masker().mask(&text),
            "images": [],
            "origin": "verify",
        });
        if hub.begin(user, "verify").is_ok() {
            hub.add_fix();
            tokio::spawn(hub.clone().run_turn(state.clone(), text, Vec::new()));
            return VerifyEnd::Fix;
        }
    }
    if status == "passed" {
        VerifyEnd::Clear
    } else {
        VerifyEnd::Red
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_steps(
    state: &AppState,
    hub: &Arc<Hub>,
    client: &enginex_codex::Client,
    cwd: &str,
    steps: &[Step],
    tid: &str,
    id: i64,
    attempt: u32,
) -> (&'static str, Vec<Value>) {
    let mut results = Vec::new();
    for s in steps {
        let pid = format!("verify-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        if !hub.verify_step(Some(pid.clone())) {
            return ("cancelled", results);
        }
        let mut params =
            enginex_codex::types::command_exec(&["bash", "-lc", &s.run], cwd, Some(&pid), None, Some(s.timeout * 1000));
        params["outputBytesCap"] = json!(OUTPUT_CAP);
        let started = std::time::Instant::now();
        let r = client
            .request_with_timeout("command/exec", params, Some(Duration::from_secs(s.timeout + 30)))
            .await;
        let ms = started.elapsed().as_millis() as u64;
        if hub.verify_cancelled() {
            return ("cancelled", results);
        }
        let (code, output, timed_out) = match r {
            Ok(v) => {
                let out = format!(
                    "{}{}",
                    v["stdout"].as_str().unwrap_or(""),
                    v["stderr"].as_str().unwrap_or("")
                );
                let code = v["exitCode"].as_i64().unwrap_or(-1);
                (code, out, ms >= s.timeout * 1000)
            }
            Err(enginex_codex::Error::Timeout(_)) => (-1, String::new(), true),
            Err(e) => {
                results.push(json!({"name": s.name, "run": s.run, "error": e.to_string()}));
                return ("error", results);
            }
        };
        let output = state.masker().mask(&tail_output(&output)).into_owned();
        results.push(
            json!({"name": s.name, "run": s.run, "exit_code": code, "duration_ms": ms,
            "timed_out": timed_out, "output": output}),
        );
        let _ = sqlx::query("UPDATE verifications SET steps = ? WHERE id = ?")
            .bind(Value::Array(results.clone()).to_string())
            .bind(id)
            .execute(state.db())
            .await;
        emit(state, hub, tid, id, "running", attempt, &Value::Array(results.clone())).await;
        if code != 0 || timed_out {
            return ("failed", results);
        }
    }
    ("passed", results)
}

/// Message du tour de correction (fin de la sortie en bloc de code).
pub fn fix_message(results: &Value, attempt: u32, fix: u32, max: i64) -> String {
    let last = results
        .as_array()
        .and_then(|a| a.last())
        .cloned()
        .unwrap_or(Value::Null);
    let delay = if last["timed_out"] == true {
        " [délai dépassé]"
    } else {
        ""
    };
    format!(
        "La vérification automatique d'EngineX a échoué (essai {attempt}, correction {fix}/{max}).\n\
         Étape « {} » : `{}` → code {}{delay}.\nFin de la sortie :\n```\n{}\n```\n\
         Corrige le problème puis termine ton tour. EngineX relancera la vérification.",
        last["name"].as_str().unwrap_or(""),
        last["run"].as_str().unwrap_or(""),
        last["exit_code"].as_i64().unwrap_or(-1),
        last["output"].as_str().unwrap_or("").replace("```", "'''"),
    )
}

async fn insert(state: &AppState, sid: &str, tid: &str, attempt: u32, status: &str, steps: &Value) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO verifications (session_id, turn_id, attempt, status, steps, started_at, completed_at) \
         VALUES (?, ?, ?, ?, ?, ?, CASE WHEN ? = 'running' THEN NULL ELSE ? END) RETURNING id",
    )
    .bind(sid)
    .bind(tid)
    .bind(attempt)
    .bind(status)
    .bind(steps.to_string())
    .bind(now())
    .bind(status)
    .bind(now())
    .fetch_one(state.db())
    .await
    .unwrap_or(0)
}

async fn finish(state: &AppState, id: i64, status: &str, steps: &Value) {
    let _ = sqlx::query("UPDATE verifications SET status = ?, steps = ?, completed_at = ? WHERE id = ?")
        .bind(status)
        .bind(steps.to_string())
        .bind(now())
        .bind(id)
        .execute(state.db())
        .await;
}

async fn emit(state: &AppState, hub: &Hub, tid: &str, id: i64, status: &str, attempt: u32, steps: &Value) {
    let sha = if status == "passed" {
        sqlx::query_scalar::<_, Option<String>>("SELECT verified_sha FROM verifications WHERE id=? AND status='passed'")
            .bind(id)
            .fetch_optional(state.db())
            .await
            .ok()
            .flatten()
            .flatten()
    } else {
        None
    };
    hub.emit_event(
        "verify",
        json!({"turn_id": tid, "id": id, "verified_sha":sha,"status": status, "attempt": attempt,
            "fixes_done": hub.fixes_done(), "max_fixes": max_fixes(state).await, "steps": steps}),
    );
}

/// Vérifications d'une session, par tour (détail de la session).
/// `(id, turn_id, attempt, status, steps, started_at, finished_at)`.
type VerifyRow = (i64, String, i64, String, String, i64, Option<i64>, Option<String>);

pub async fn by_turn(
    state: &AppState,
    sid: &str,
    ids: &str,
) -> Result<std::collections::HashMap<String, Vec<Value>>, ApiError> {
    let rows: Vec<VerifyRow> = sqlx::query_as(
        "SELECT id, turn_id, attempt, status, steps, started_at, completed_at,verified_sha FROM verifications \
         WHERE session_id = ? AND turn_id IN (SELECT value FROM json_each(?)) ORDER BY id",
    )
    .bind(sid)
    .bind(ids)
    .fetch_all(state.db())
    .await?;
    let mut out: std::collections::HashMap<String, Vec<Value>> = Default::default();
    for (id, tid, attempt, status, steps, s, c, sha) in rows {
        out.entry(tid.clone()).or_default().push(json!({
            "id": id, "turn_id": tid, "verified_sha":sha,"attempt": attempt, "status": status,
            "steps": serde_json::from_str::<Value>(&steps).unwrap_or(Value::Null),
            "started_at": s, "completed_at": c,
        }));
    }
    Ok(out)
}

// ---- Routes ----

async fn work_of(state: &AppState, id: &str) -> Result<std::path::PathBuf, ApiError> {
    let r = sessions::row(state, id).await?;
    Ok(snapshots::folder(state, &r).await?.work)
}

pub async fn get(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    let w = work_of(&state, &id).await?;
    let r = tokio::task::spawn_blocking(move || load(&w))
        .await
        .map_err(|e| ApiError::Internal(e.into()))?;
    Ok(Json(match r {
        Recipe::File(s) => json!({"source": "file", "steps": s}),
        Recipe::Detected(s) => json!({"source": "detected", "steps": s}),
        Recipe::None => json!({"source": "none", "steps": []}),
        Recipe::Invalid(e) => json!({"source": "file", "steps": [], "error": e}),
    }))
}

/// Écrit la recette détectée dans `.enginex/verify.toml`.
pub async fn save(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    let w = work_of(&state, &id).await?;
    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        if files::kind_beneath(&w, RECIPE).is_some() {
            return Err(ApiError::RecipeExists);
        }
        let steps = detect(&w);
        if steps.is_empty() {
            return Err(ApiError::NoRecipe);
        }
        let mut text = String::from("# Vérification lancée par EngineX après chaque tour qui change des fichiers.\n");
        for s in steps {
            text.push_str(&format!(
                "\n[[step]]\nname = {}\nrun = {}\ntimeout = {}\n",
                toml_str(&s.name),
                toml_str(&s.run),
                s.timeout
            ));
        }
        files::create_beneath(&w, RECIPE, text.as_bytes()).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                ApiError::RecipeExists
            } else {
                ApiError::Internal(e.into())
            }
        })
    })
    .await
    .map_err(|e| ApiError::Internal(e.into()))??;
    Ok(Json(json!({ "ok": true })))
}

fn toml_str(s: &str) -> String {
    Value::String(s.to_string()).to_string()
}

/// Vérification à la main (sandbox démarrée au besoin), sur le dernier tour.
pub async fn run_now(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    sessions::row(&state, &id).await?;
    let hub = bridge::hub(&state, &id);
    if hub.busy() {
        return Err(ApiError::TurnInProgress);
    }
    let w = work_of(&state, &id).await?;
    if matches!(
        tokio::task::spawn_blocking(move || load(&w))
            .await
            .unwrap_or(Recipe::None),
        Recipe::None
    ) {
        return Err(ApiError::NoRecipe);
    }
    let tid: Option<String> = sqlx::query_scalar(
        "SELECT id FROM chat_turns WHERE session_id = ? ORDER BY started_at DESC, rowid DESC LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(state.db())
    .await?;
    let tid = tid.ok_or(ApiError::NotFound)?;
    state.0.sandboxes.backend()?;
    tokio::spawn(async move { run(&state, &hub, &tid).await });
    Ok(Json(json!({ "ok": true })))
}
