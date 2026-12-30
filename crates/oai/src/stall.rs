//! Réponse finie sans appel d'outil alors que le travail ne l'est pas : rien
//! d'écrit, un appel resté en texte, ou une action annoncée sans être lancée
//! (« Je l'ajoute à config.js. »). Un harnais prend un message sans appel pour
//! la fin du tour : la session s'arrêterait au milieu.
//!
//! La détection peut se tromper : la relance laisse au modèle la possibilité
//! de répondre [`DONE`], que personne ne voit.

use std::sync::LazyLock;

use regex::Regex;

/// Réponse demandée au modèle quand il n'y avait rien à relancer.
pub const DONE: &str = "DONE";

fn re(s: &str) -> Regex {
    Regex::new(s).expect("expression")
}

/// Mots qui introduisent la phrase sans en changer le sens.
const LINK: &str = r"(?:(?:ok|okay|bon|bien|parfait|super|alors|donc|et|ensuite|puis|maintenant|enfin|(?:tout )?d['’]abord|now|next|then|first|finally|great|good|perfect|so|and|also|alright|however)[\s,:;–—-]+)*";

/// Appel resté en texte : l'analyseur du moteur ne l'a pas reconnu.
static RAW_CALL: LazyLock<Regex> = LazyLock::new(|| re(r"\[TOOL_CALLS\]|<\|?tool_call|<function=|<invoke"));
static CODE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)```.*?(?:```|$)"));
static CLAUSE: LazyLock<Regex> = LazyLock::new(|| re(r"(?:[.!?…]|\s*;)\s+|\s+[–—]\s+|,\s+(?:so|donc|but|mais)\s+"));
/// « Je vérifie », « Commençons », « Let me check », « Rewriting the ».
static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)^{LINK}(?:je\b|j['’]|on va\b|nous allons\b|(?:commenç|regard|vérifi|pass|test|lanç|relanç|continu|repren|voy|essay|all|fais|écriv|cré|ajout|corrige|termin)ons\b|let me\b|let['’]s\b|i['’]ll\b|i will\b|i['’]m\b|i am going to\b|i need to\b|\w{{2,}}ing (?:the|a|an|it|them|this|that|these|with|to|now)\b)"
    ))
});
/// « Maintenant le moteur », « Dernier test », « Next, the controls ».
static STEP: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(?:(?:ok|bon|bien|alors|donc|et)[\s,]+)?(?:ensuite|maintenant|d['’]abord|derniers?|dernières?|now|next|first|then)\b",
    )
});
/// Première personne, mais rien à lancer : un constat, une offre, une attente.
static NOT_ACTION: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)^{LINK}(?:(?:je\s+|j['’])(?:ne\b|n['’]|(?:l['’]|les |lui |leur |vous |te |t['’]|me |m['’]|y |en )?(?:ai|suis|avais|étais|aurais|serais|aurai)\b|vous\b|te\b|t['’]|reste\b|peux\b|pourrais\b|pourrai\b|pense\b|crois\b|recommande\b|conseille\b|suggère\b|propose\b|préfère\b|souhaite\b|constate\b|sais\b|considère\b|m['’]arrête\b|m['’]excuse\b|espère\b|attends\b|estime\b|aimerais\b|imagine\b)|let me know\b|i['’]ll (?:be|wait|leave|let you)\b|i['’]m (?:waiting|ready|done|sorry|not|unable|here)\b|(?:every|any|some|no)thing\b|during\b)"
    ))
});

/// `text` : réponse entière d'un modèle qui n'a appelé aucun outil. Seule la
/// dernière ligne compte : un compte rendu ne finit pas sur « Je vérifie ».
pub fn unfinished(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || RAW_CALL.is_match(text) {
        return true;
    }
    if text.ends_with('?') {
        return false;
    }
    // Un titre sans rien dessous annonce la partie suivante.
    let heading = text.lines().last().is_some_and(|l| l.trim_start().starts_with('#'));
    if text.ends_with(':') || heading {
        return true;
    }
    // Un petit modèle glisse parfois un accent grave dans un mot (« J`e crée »).
    let prose = CODE.replace_all(text, " ").replace('`', "");
    let Some(last) = prose.lines().map(str::trim).rfind(|l| !l.is_empty()) else {
        return false;
    };
    let marks = |c: char| matches!(c, '*' | '_' | '>' | '-' | '•' | ' ');
    let clauses: Vec<&str> = CLAUSE
        .split(last)
        .map(|c| c.trim_matches(marks))
        .filter(|c| !c.is_empty())
        .collect();
    clauses
        .iter()
        .rev()
        .take(2)
        .any(|c| !NOT_ACTION.is_match(c) && (ACTION.is_match(c) || STEP.is_match(c)))
}

fn word(text: &str) -> &str {
    text.trim_matches(|c: char| !c.is_alphanumeric())
}

/// Le modèle dit seulement que tout était fait.
pub fn said_done(text: &str) -> bool {
    word(text).eq_ignore_ascii_case(DONE)
}

/// Début de réponse qui peut encore n'être que [`DONE`].
pub fn may_be_done(text: &str) -> bool {
    let w = word(text);
    w.is_ascii() && DONE.starts_with(&w.to_ascii_uppercase())
}
