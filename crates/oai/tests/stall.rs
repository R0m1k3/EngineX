//! Fins de réponse relevées dans de vraies sessions : le modèle annonce une
//! action sans la lancer (« Je l'ajoute à config.js. »), et le tour s'arrête.

use enginex_oai::stall::{said_done, unfinished};
use serde_json::Value;

fn samples(kind: &str) -> Vec<String> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fins-de-reponse.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    serde_json::from_value(v[kind].clone()).unwrap()
}

#[test]
fn an_announced_action_is_not_the_end_of_the_work() {
    let missed: Vec<String> = samples("a_suivre").into_iter().filter(|t| !unfinished(t)).collect();
    assert!(missed.is_empty(), "{missed:#?}");
}

#[test]
fn a_real_answer_is_left_alone() {
    let wrong: Vec<String> = samples("finies").into_iter().filter(|t| unfinished(t)).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn done_is_recognized_with_its_decorations() {
    for t in ["DONE", " done.\n", "**DONE**", "Done!"] {
        assert!(said_done(t), "{t:?}");
    }
    for t in ["", "Done: the file is fixed.", "undone", "D"] {
        assert!(!said_done(t), "{t:?}");
    }
}
