//! Boîte noire : l'état de la machine, écrit au fil de l'eau dans
//! `<data>/blackbox.json`. Un arrêt demandé ferme le fichier. S'il est resté
//! ouvert, la machine ou EngineX s'est arrêté sans prévenir : le démarrage
//! suivant le dit dans le fil, avec le dernier relevé.

use std::{
    collections::VecDeque,
    io::Write,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use enginex_engine::{
    probe::{GpuLoad, read_gpu_loads},
    supervisor::EngineState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    feed,
    state::{AppState, now},
};

const FILE: &str = "blackbox.json";
/// Relevés gardés : les deux dernières minutes de calcul.
const KEEP: usize = 40;
/// Écart entre deux relevés pendant un calcul ou un chargement.
pub const PERIOD: Duration = Duration::from_secs(3);
/// Au repos, un relevé par minute suffit tant que rien ne change.
const IDLE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Reading {
    at: i64,
    /// `turn` (réponse en cours), `load` (chargement) ou `idle`.
    doing: String,
    preset: Option<String>,
    ram_mib: Option<u64>,
    cards: Vec<GpuLoad>,
    /// Réponse de nvidia-smi quand il ne rend aucune carte.
    error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Record {
    /// Démarrage de la machine (`boot_id` du noyau, commun aux conteneurs).
    boot: String,
    closed: bool,
    readings: VecDeque<Reading>,
}

#[derive(Default)]
pub struct BlackBox {
    current: Mutex<Record>,
    last_stop: Mutex<Option<Value>>,
}

fn save(path: &Path, r: &Record) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(r)?)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// Lit le relevé de l'exécution précédente, puis tient celui de celle-ci.
pub async fn open(state: &AppState) {
    let path = state.config().data_dir.join(FILE);
    let boot = tokio::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .await
        .unwrap_or_default()
        .trim()
        .to_string();
    let before = tokio::fs::read(&path)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
    if let Some(r) = before.filter(|r| !r.closed) {
        let host = r.boot != boot;
        let (title, body) = describe(&r, host, now());
        tracing::warn!("{title}. {body}");
        *state.0.blackbox.last_stop.lock().expect("boîte noire") = Some(json!({"host": host, "readings": r.readings}));
        if let Err(e) = feed::post(
            state,
            feed::Note::new("system", "error", title).body(body).link("/system"),
        )
        .await
        {
            tracing::warn!("fil de notifications : {e}");
        }
    }
    state.0.blackbox.current.lock().expect("boîte noire").boot = boot;
    note(state).await;
    let state = state.clone();
    tokio::spawn(async move {
        let mut last = (Instant::now(), activity(&state));
        loop {
            tokio::time::sleep(state.config().timings.blackbox).await;
            let act = activity(&state);
            if act.0 == "idle" && act == last.1 && last.0.elapsed() < IDLE {
                continue;
            }
            last = (Instant::now(), act);
            if !note(&state).await {
                return;
            }
        }
    });
}

/// Ce que fait le moteur, et avec quel preset.
fn activity(state: &AppState) -> (&'static str, Option<String>) {
    let doing = if matches!(state.supervisor().state(), EngineState::Starting { .. }) {
        "load"
    } else if state.0.queue.is_idle() {
        "idle"
    } else {
        "turn"
    };
    (doing, crate::presets::running(state).map(|p| p.name))
}

/// Ajoute un relevé ; faux une fois le fichier fermé.
async fn note(state: &AppState) -> bool {
    let (cards, error) = match read_gpu_loads(&state.config().nvidia_smi).await {
        Ok(cards) => (cards, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let (doing, preset) = activity(state);
    let reading = Reading {
        at: now(),
        doing: doing.into(),
        preset,
        ram_mib: crate::system::available_ram_mib().await,
        cards,
        error,
    };
    let state = state.clone();
    let write = move || {
        let mut r = state.0.blackbox.current.lock().expect("boîte noire");
        if r.closed {
            return false;
        }
        r.readings.push_back(reading);
        while r.readings.len() > KEEP {
            r.readings.pop_front();
        }
        if let Err(e) = save(&state.config().data_dir.join(FILE), &r) {
            tracing::warn!("boîte noire : {e}");
        }
        true
    };
    tokio::task::spawn_blocking(write).await.unwrap_or(false)
}

/// Arrêt ou relance demandé : le prochain démarrage n'aura rien à signaler.
pub fn close(state: &AppState) {
    let mut r = state.0.blackbox.current.lock().expect("boîte noire");
    r.closed = true;
    if let Err(e) = save(&state.config().data_dir.join(FILE), &r) {
        tracing::warn!("boîte noire : {e}");
    }
}

/// Relevés de cette exécution et, s'il y a lieu, l'arrêt brutal d'avant.
pub fn view(state: &AppState) -> (Value, Value) {
    let b = &state.0.blackbox;
    let now = json!(b.current.lock().expect("boîte noire").readings);
    (now, json!(*b.last_stop.lock().expect("boîte noire")))
}

/// Un chiffre après la virgule, à la française.
fn decimal(v: f64) -> String {
    format!("{v:.1}").replace('.', ",")
}

fn ago(s: i64) -> String {
    match s.max(0) {
        s if s < 90 => format!("il y a {s} s"),
        s if s < 5400 => format!("il y a {} min", s / 60),
        s => format!("il y a {} h", s / 3600),
    }
}

fn describe(r: &Record, host: bool, now: i64) -> (String, String) {
    let title = if host {
        "La machine s'est arrêtée sans prévenir"
    } else {
        "EngineX s'est arrêté sans prévenir"
    };
    let Some(l) = r.readings.back() else {
        return (title.into(), String::new());
    };
    let name = l.preset.as_deref().map(|p| format!(" de « {p} »")).unwrap_or_default();
    let during = match l.doing.as_str() {
        "turn" => format!("pendant une réponse{name}"),
        "load" => format!("pendant le chargement{name}"),
        _ => "au repos".into(),
    };
    let mut body = vec![format!("Dernier relevé {}, {during}.", ago(now - l.at))];
    if let Some(mib) = l.ram_mib {
        body.push(format!("Mémoire vive libre : {} Go.", decimal(mib as f64 / 1024.)));
    }
    for c in &l.cards {
        let mut facts = Vec::new();
        if let Some(t) = c.temp_c {
            facts.push(format!("{t} °C"));
        }
        if let Some(w) = c.watts {
            let limit = c.limit_watts.map(|l| format!(" sur {l:.0}")).unwrap_or_default();
            facts.push(format!("{w:.0} W{limit}"));
        }
        if let Some(link) = &c.link {
            facts.push(format!("PCIe {link}"));
        }
        let card = c.name.trim_start_matches("NVIDIA ").trim_start_matches("GeForce ");
        body.push(format!("{card} : {}.", facts.join(", ")));
    }
    if let Some(e) = &l.error {
        body.push(format!("nvidia-smi : {e}."));
    }
    (title.into(), body.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(l: Reading) -> Record {
        Record {
            readings: [l].into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_report_only_says_what_was_read() {
        let l = Reading {
            at: 1000,
            doing: "load".into(),
            preset: Some("Muse".into()),
            error: Some("exit 255 : Unable to determine the device handle for GPU1".into()),
            ..Default::default()
        };
        let (title, body) = describe(&record(l), false, 1012);
        assert_eq!(title, "EngineX s'est arrêté sans prévenir");
        assert_eq!(
            body,
            "Dernier relevé il y a 12 s, pendant le chargement de « Muse ». \
             nvidia-smi : exit 255 : Unable to determine the device handle for GPU1."
        );
        assert_eq!(describe(&Record::default(), true, 0).1, "");
    }

    #[test]
    fn ages_are_rounded_down_to_a_readable_unit() {
        assert_eq!(ago(-4), "il y a 0 s");
        assert_eq!(ago(1859), "il y a 30 min");
        assert_eq!(ago(9000), "il y a 2 h");
    }
}
