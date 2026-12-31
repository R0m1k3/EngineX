//! Requête Responses → requête `/v1/chat/completions` de `llama-server`.
//!
//! Règles (plan de l'étape 3, §2) :
//! - `developer`/`system` du début fusionnés en un `system` ; plus loin, ils
//!   deviennent des `user` préfixés `[Consigne système]` (gabarits stricts) ;
//! - `user` successifs fusionnés ;
//! - `reasoning` → `reasoning_content` du message `assistant` qui suit ;
//! - `function_call` → `tool_calls` du message `assistant` en cours ;
//! - `function_call_output` → message `tool` (images dans un `user` après) ;
//! - outils `namespace` aplatis (`names.rs`) ; le reste ignoré et compté.

use std::collections::{BTreeMap, HashMap};

use enginex_hub::sampling::Sampling;
use serde_json::{Map, Value, json};

use crate::catalog;
use crate::history;
use crate::names::NameMap;
use crate::sampling;
use crate::types::{Input, ResponsesRequest};

#[derive(Default)]
pub struct Ctx {
    pub model_name: String,
    pub sampling: Sampling,
    pub vision: bool,
    pub think: Think,
    /// Outils de la conversation, remis dans sa demande de résumé que Codex
    /// envoie sans eux (vide : demande traduite telle quelle).
    pub kept_tools: Vec<Value>,
    /// Taille du contexte en jetons ; 0 = inconnue, l'historique s'allège alors
    /// à chaque étape.
    pub window: u64,
    /// Le moteur lit les appels à des outils qu'on ne lui a pas déclarés.
    pub any_tool: bool,
}

/// L'historique s'allège au-delà de cette part du contexte (en centièmes)…
const LIGHT_FROM: u64 = 65;
/// … si cela libère au moins cette fraction du contexte…
const LIGHT_GAIN: u64 = 8;
/// … ou, quelle que soit la place gagnée, au-delà de cette part.
const LIGHT_FULL: u64 = 85;

/// Réflexion du preset, réglée ensuite requête par requête selon l'effort
/// demandé par Codex (`reasoning.effort`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Think {
    /// Réflexion permise par le preset (sinon rien n'est envoyé).
    pub on: bool,
    /// Budget du preset (`--reasoning-budget`) ; `None` = illimité.
    pub budget: Option<u64>,
    /// Niveaux d'effort propres au gabarit du modèle (`/props`,
    /// `reasoning_effort_levels`), en masque sur [`EFFORTS`] ; 0 = aucun.
    pub levels: u8,
    /// Le gabarit écrit l'effort en tête du texte : un autre effort pour le
    /// résumé ferait relire toute la conversation.
    pub in_head: bool,
}

/// Efforts connus, du plus faible au plus fort.
pub const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// Masque des niveaux d'effort annoncés par le gabarit (`off`, `none` et les
/// inconnus ignorés).
pub fn effort_mask<'a>(levels: impl IntoIterator<Item = &'a str>) -> u8 {
    levels
        .into_iter()
        .filter_map(|l| EFFORTS.iter().position(|e| *e == l))
        .fold(0, |m, i| m | 1 << i)
}

/// Niveau du gabarit le plus proche de l'effort demandé (à égalité, le plus
/// fort) : Qwen4 n'a que `low`/`high`/`xhigh`, `medium` y devient `high`.
/// `None` sans niveaux propres ou pour un effort inconnu.
pub fn native_effort(effort: Option<&str>, levels: u8) -> Option<&'static str> {
    let e = match effort? {
        "ultra" => "max",
        e => e,
    };
    let want = EFFORTS.iter().position(|x| *x == e)?;
    (0..EFFORTS.len())
        .filter(|i| levels & (1 << i) != 0)
        .min_by_key(|i| (i.abs_diff(want), std::cmp::Reverse(*i)))
        .map(|i| EFFORTS[i])
}

/// Début de la consigne de compactage de Codex (la sienne et celle d'EngineX).
pub const COMPACTION_MARK: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION";

/// Budget de réflexion d'un effort, par rapport à celui du preset `b` :
/// `none`/`minimal` = sans réflexion (`Some(0)`), `low` = b/4 (4096 si le
/// preset est illimité), `medium` = b, `high` et plus = 2b ; effort absent ou
/// inconnu, ou preset illimité = `None` (réglage du preset).
pub fn effort_budget(effort: Option<&str>, b: Option<u64>) -> Option<u64> {
    match (effort?, b) {
        ("none" | "minimal", _) => Some(0),
        ("low", Some(b)) => Some((b / 4).max(1024)),
        ("low", None) => Some(4096),
        ("medium", Some(b)) => Some(b),
        ("high" | "xhigh" | "max" | "ultra", Some(b)) => Some(b.saturating_mul(2)),
        _ => None,
    }
}

/// Texte du dernier message utilisateur de la requête.
fn last_user_text(input: &Input) -> Option<String> {
    match input {
        Input::Text(t) => Some(t.clone()),
        Input::Items(items) => items
            .iter()
            .rev()
            .find(|it| str_field(it, "role") == Some("user") && matches!(str_field(it, "type"), None | Some("message")))
            .map(|it| match it.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            }),
    }
}

/// Réflexion de la requête : coupée pour un résumé (`summary` : il n'en a pas
/// besoin) et pour l'effort `none`/`minimal`, budget par requête sinon.
fn apply_think(body: &mut Map<String, Value>, req: &ResponsesRequest, think: Think, summary: bool) {
    if !think.on {
        return;
    }
    let effort = req
        .extra
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str);
    let budget = if summary {
        Some(0)
    } else {
        effort_budget(effort, think.budget)
    };
    match budget {
        Some(0) => {
            body.insert("reasoning_effort".into(), json!("none"));
            return;
        }
        Some(n) => {
            body.insert("reasoning_budget_tokens".into(), json!(n));
        }
        None => {}
    }
    // Modèle à niveaux d'effort propres (Qwen4) : le niveau en plus du budget.
    if !summary && let Some(level) = native_effort(effort, think.levels) {
        body.insert("reasoning_effort".into(), json!(level));
    }
}

#[derive(Debug)]
pub struct Translated {
    pub body: Value,
    pub names: NameMap,
    /// Éléments et outils ignorés (`item:web_search_call`, `tool:web_search`).
    pub dropped: BTreeMap<String, usize>,
    /// Outils annoncés par leur nom seulement, avec leur description complète.
    pub announced: Vec<Value>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum TranslateError {
    #[error("seul le mode streamé est pris en charge (stream: true)")]
    StreamRequired,
    #[error("previous_response_id n'est pas pris en charge : envoyer l'historique complet")]
    PreviousResponse,
    #[error("Le modèle actif ne lit pas les images")]
    NoVision,
    #[error("{0}")]
    Invalid(String),
}

impl TranslateError {
    pub fn code(&self) -> &'static str {
        match self {
            TranslateError::StreamRequired => "stream_required",
            TranslateError::PreviousResponse => "previous_response_not_supported",
            TranslateError::NoVision => "no_vision",
            TranslateError::Invalid(_) => "invalid_request_error",
        }
    }
}

const SYSTEM_PREFIX: &str = "[Consigne système]\n";

/// Parties d'un message `user` : texte ou image.
/// Mis à la place d'une image de l'historique pour un modèle sans vision.
pub const OMITTED_IMAGE: &str = "[image omise : le modèle actif ne lit pas les images]";

#[derive(Clone)]
enum Part {
    Text(String),
    Image(String),
}

struct Builder<'a> {
    ctx: &'a Ctx,
    names: NameMap,
    dropped: BTreeMap<String, usize>,
    head: Vec<String>,
    in_head: bool,
    msgs: Vec<Msg>,
    reasoning: Option<String>,
    tool_images: Vec<Part>,
    /// Message `user` qui ouvre le tour en cours (notes de `history`).
    /// Début de chaque tour (index du message utilisateur).
    turn_starts: Vec<usize>,
}

enum Msg {
    User(Vec<Part>),
    Assistant {
        content: Option<String>,
        reasoning: Option<String>,
        calls: Vec<Value>,
    },
    Tool {
        call_id: String,
        content: String,
    },
}

/// Une image compte pour environ mille jetons.
const IMAGE_BYTES: usize = 3500;

impl Msg {
    /// Taille du texte envoyé au modèle.
    fn bytes(&self) -> usize {
        let len = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        match self {
            Msg::User(parts) => parts
                .iter()
                .map(|p| match p {
                    Part::Text(t) => t.len(),
                    Part::Image(_) => IMAGE_BYTES,
                })
                .sum(),
            Msg::Assistant {
                content,
                reasoning,
                calls,
            } => {
                let args = calls.iter().filter_map(|c| c.pointer("/function/arguments")?.as_str());
                len(content) + len(reasoning) + args.map(str::len).sum::<usize>()
            }
            Msg::Tool { content, .. } => content.len(),
        }
    }
}

fn str_field<'v>(v: &'v Value, k: &str) -> Option<&'v str> {
    v.get(k).and_then(Value::as_str)
}

fn image_url(part: &Value) -> Option<String> {
    match part.get("image_url") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o.get("url").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

impl<'a> Builder<'a> {
    fn new(ctx: &'a Ctx) -> Self {
        Builder {
            ctx,
            names: NameMap::new(),
            dropped: BTreeMap::new(),
            head: Vec::new(),
            in_head: true,
            msgs: Vec::new(),
            reasoning: None,
            tool_images: Vec::new(),
            turn_starts: Vec::new(),
        }
    }

    fn drop(&mut self, what: String) {
        *self.dropped.entry(what).or_insert(0) += 1;
    }

    /// Parties d'un contenu (chaîne ou liste de parties).
    fn parts(&mut self, content: Option<&Value>) -> Result<Vec<Part>, TranslateError> {
        let mut out = Vec::new();
        match content {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => out.push(Part::Text(s.clone())),
            Some(Value::Array(items)) => {
                for p in items {
                    match str_field(p, "type").unwrap_or("") {
                        "input_text" | "output_text" | "text" | "refusal" => {
                            let t = str_field(p, "text").or_else(|| str_field(p, "refusal")).unwrap_or("");
                            out.push(Part::Text(t.to_string()));
                        }
                        "input_image" => {
                            // Sans vision : tranché à la fin (`vision_gate`).
                            match image_url(p) {
                                Some(url) => out.push(Part::Image(url)),
                                None => self.drop("part:input_image(file_id)".into()),
                            }
                        }
                        other => self.drop(format!("part:{other}")),
                    }
                }
            }
            Some(_) => return Err(TranslateError::Invalid("content : chaîne ou liste attendue".into())),
        }
        Ok(out)
    }

    fn text_of(parts: &[Part]) -> String {
        parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.as_str()),
                Part::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn push_user(&mut self, parts: Vec<Part>) {
        if parts.is_empty() {
            return;
        }
        if let Some(Msg::User(prev)) = self.msgs.last_mut() {
            prev.extend(parts);
        } else {
            self.msgs.push(Msg::User(parts));
        }
    }

    fn flush_tool_images(&mut self) {
        if !self.tool_images.is_empty() {
            let imgs = std::mem::take(&mut self.tool_images);
            self.push_user(imgs);
        }
    }

    fn item(&mut self, item: &Value) -> Result<(), TranslateError> {
        let kind = match str_field(item, "type") {
            Some(t) => t,
            None if item.get("role").is_some() => "message",
            None => return Err(TranslateError::Invalid("élément d'input sans type".into())),
        };
        if kind != "function_call_output" {
            self.flush_tool_images();
        }
        match kind {
            "message" => self.message(item)?,
            "reasoning" => {
                self.in_head = false;
                let from = |field: &str| -> Option<String> {
                    let parts = item.get(field)?.as_array()?;
                    let texts: Vec<&str> = parts.iter().filter_map(|p| str_field(p, "text")).collect();
                    (!texts.is_empty()).then(|| texts.join("\n"))
                };
                if let Some(text) = from("content").or_else(|| from("summary")) {
                    self.reasoning = Some(match self.reasoning.take() {
                        Some(prev) => format!("{prev}\n{text}"),
                        None => text,
                    });
                }
            }
            "function_call" => {
                self.in_head = false;
                let name = str_field(item, "name").unwrap_or("");
                let flat = self.names.insert(str_field(item, "namespace"), name);
                let raw = str_field(item, "arguments").unwrap_or("");
                // Appel coupé gardé par Codex : llama.cpp refuserait toute la
                // requête (« Failed to parse tool call arguments as JSON »).
                let args = if crate::stream::args_complete(raw) {
                    raw.to_string()
                } else {
                    json!({"enginex_erreur": format!(
                        "arguments incomplets ({} caractères, sortie coupée) : appel non exécuté",
                        raw.chars().count()
                    )})
                    .to_string()
                };
                let call = json!({
                    "id": str_field(item, "call_id").unwrap_or(""),
                    "type": "function",
                    "function": {"name": flat, "arguments": args},
                });
                let pending = self.reasoning.take();
                match self.msgs.last_mut() {
                    Some(Msg::Assistant { calls, reasoning, .. }) => {
                        calls.push(call);
                        if let Some(r) = pending {
                            *reasoning = Some(match reasoning.take() {
                                Some(prev) => format!("{prev}\n{r}"),
                                None => r,
                            });
                        }
                    }
                    _ => self.msgs.push(Msg::Assistant {
                        content: None,
                        reasoning: pending,
                        calls: vec![call],
                    }),
                }
            }
            "function_call_output" => {
                self.in_head = false;
                let call_id = str_field(item, "call_id").unwrap_or("").to_string();
                let (text, images) = match item.get("output") {
                    Some(Value::String(s)) => (s.clone(), Vec::new()),
                    Some(Value::Array(_)) => {
                        let parts = self.parts(item.get("output"))?;
                        let imgs = parts.iter().filter(|p| matches!(p, Part::Image(_))).cloned().collect();
                        (Self::text_of(&parts), imgs)
                    }
                    Some(Value::Object(o)) => (
                        o.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
                        Vec::new(),
                    ),
                    _ => (String::new(), Vec::new()),
                };
                self.msgs.push(Msg::Tool { call_id, content: text });
                self.tool_images.extend(images);
            }
            other => self.drop(format!("item:{other}")),
        }
        Ok(())
    }

    fn message(&mut self, item: &Value) -> Result<(), TranslateError> {
        let role = str_field(item, "role").unwrap_or("user");
        let parts = self.parts(item.get("content"))?;
        match role {
            "developer" | "system" => {
                let text = Self::text_of(&parts);
                if self.in_head {
                    self.head.push(text);
                } else {
                    self.push_user(vec![Part::Text(format!("{SYSTEM_PREFIX}{text}"))]);
                }
            }
            "assistant" => {
                self.in_head = false;
                let reasoning = self.reasoning.take();
                self.msgs.push(Msg::Assistant {
                    content: Some(Self::text_of(&parts)),
                    reasoning,
                    calls: Vec::new(),
                });
            }
            _ => {
                self.in_head = false;
                // Un raisonnement non suivi d'une réponse est perdu.
                self.reasoning = None;
                self.push_user(parts);
                self.turn_starts.push(self.msgs.len().saturating_sub(1));
            }
        }
        Ok(())
    }

    /// Allège l'historique (`history`) : anciennes écritures résumées, anciennes
    /// sorties raccourcies, notes de chaque tour. Les deux dernières étapes
    /// restent entières. Les notes sont calculées tour par tour et restent dans
    /// les tours passés : un tour fini rend le même texte qu'en cours de tour.
    fn lighten(&mut self, tools: &[Value], summary: bool) {
        let mut bounds: Vec<usize> = std::iter::once(0)
            .chain(self.turn_starts.iter().copied())
            .map(|i| i.min(self.msgs.len()))
            .collect();
        bounds.dedup();
        bounds.push(self.msgs.len());
        let outputs: HashMap<&str, &str> = self
            .msgs
            .iter()
            .filter_map(|m| match m {
                Msg::Tool { call_id, content } => Some((call_id.as_str(), content.as_str())),
                _ => None,
            })
            .collect();
        let mut notes: HashMap<String, String> = HashMap::new();
        for w in bounds.windows(2) {
            let turn_calls: Vec<(String, String)> = self.msgs[w[0]..w[1]]
                .iter()
                .filter_map(|m| match m {
                    Msg::Assistant { calls, .. } => Some(calls),
                    _ => None,
                })
                .flatten()
                .map(|c| {
                    let id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let args = c.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("");
                    (id, args.to_string())
                })
                .collect();
            notes.extend(history::turn_notes(turn_calls.iter().map(|(a, b)| {
                (a.as_str(), b.as_str(), outputs.get(a.as_str()).copied().unwrap_or(""))
            })));
        }
        let short = self.shortened();
        let head: usize =
            self.head.iter().map(String::len).sum::<usize>() + tools.iter().map(|t| t.to_string().len()).sum::<usize>();
        let until = self.light_until(&short, head, summary);
        for (i, (m, short)) in self.msgs.iter_mut().zip(short).enumerate() {
            if i < until
                && let Some(s) = short
            {
                *m = s;
            }
            if let Msg::Tool { call_id, content } = m
                && let Some(n) = notes.get(call_id.as_str()).filter(|_| !call_id.is_empty())
            {
                content.push_str("\n\n");
                content.push_str(n);
            }
        }
    }

    /// Version courte de chaque message, `None` s'il n'y a rien à retirer. Ne
    /// tronque ni JSON structuré, ni image, ni résultat d'un autre outil que le
    /// terminal.
    fn shortened(&self) -> Vec<Option<Msg>> {
        let mut terminals = std::collections::HashSet::new();
        let mut short = |m: &Msg| match m {
            Msg::Assistant {
                content,
                reasoning,
                calls,
            } => {
                let mut changed = false;
                let mut calls = calls.clone();
                for c in &mut calls {
                    if matches!(
                        c.pointer("/function/name").and_then(Value::as_str),
                        Some("exec_command" | "write_stdin" | "shell_command" | "shell")
                    ) && let Some(id) = c["id"].as_str().filter(|s| !s.is_empty())
                    {
                        terminals.insert(id.to_owned());
                    }
                    let args = c.pointer("/function/arguments").and_then(Value::as_str);
                    if let Some(a) = args.and_then(history::shrink_write) {
                        c["function"]["arguments"] = json!(a);
                        changed = true;
                    }
                }
                changed.then(|| Msg::Assistant {
                    content: content.clone(),
                    reasoning: reasoning.clone(),
                    calls,
                })
            }
            Msg::Tool { call_id, content }
                if terminals.contains(call_id.as_str()) && !content.trim_start().starts_with(['{', '[']) =>
            {
                let mut text = content.clone();
                history::shorten_output(&mut text);
                (text.len() < content.len()).then(|| Msg::Tool {
                    call_id: call_id.clone(),
                    content: text,
                })
            }
            _ => None,
        };
        self.msgs.iter().map(&mut short).collect()
    }

    /// Premier message qui reste entier. Raccourcir une étape change le texte,
    /// et le moteur relit tout ce qui la suit : on allège donc rarement, et d'un
    /// coup. La règle est rejouée depuis le début du fil, demande par demande :
    /// la suivante retrouve les mêmes étapes allégées, donc le même texte.
    fn light_until(&self, short: &[Option<Msg>], head: usize, summary: bool) -> usize {
        // Mesuré sur NemoChonk : 4 octets par jeton pour les consignes et les
        // outils, 3,5 pour le fil.
        let tokens = |bytes: usize| bytes as u64 * 2 / 7;
        let window = self.ctx.window;
        let (mut size, mut until) = (head as u64 / 4, 0);
        // Ce qu'alléger les messages avant `i` fait gagner.
        let mut gains = vec![0];
        let mut steps = Vec::new();
        for (i, m) in self.msgs.iter().enumerate() {
            let bytes = m.bytes();
            size += tokens(bytes);
            gains.push(gains[i] + short[i].as_ref().map_or(0, |s| tokens(bytes.saturating_sub(s.bytes()))));
            if matches!(m, Msg::Assistant { calls, .. } if !calls.is_empty()) {
                steps.push(i);
            }
            // Une demande part après un message ou après les résultats d'une étape.
            let last = i + 1 == self.msgs.len();
            let sent = match m {
                Msg::User(_) => true,
                Msg::Tool { .. } => last || !matches!(self.msgs[i + 1], Msg::Tool { .. }),
                Msg::Assistant { .. } => false,
            };
            let Some(&recent) = steps.len().checked_sub(2).map(|k| &steps[k]) else {
                continue;
            };
            if !sent || recent <= until {
                continue;
            }
            let gain = gains[recent] - gains[until];
            let full = size * 100 > window * LIGHT_FULL;
            // Le résumé repart du texte de la dernière réponse, sauf manque de place.
            let worth = size * 100 > window * LIGHT_FROM && gain * LIGHT_GAIN >= window && !(last && summary);
            if gain > 0 && (full || worth) {
                until = recent;
                size -= gain;
            }
        }
        until
    }

    /// Modèle sans vision : une image dans le dernier message est refusée
    /// (`no_vision`), celles de l'historique sont remplacées par un texte.
    /// Sans cela un fil qui a vu une image restait bloqué pour de bon après
    /// le passage à un preset sans mmproj.
    fn vision_gate(&mut self) -> Result<(), TranslateError> {
        self.flush_tool_images();
        if self.ctx.vision {
            return Ok(());
        }
        let last = self.msgs.len().saturating_sub(1);
        for (i, m) in self.msgs.iter_mut().enumerate() {
            let Msg::User(parts) = m else { continue };
            if !parts.iter().any(|p| matches!(p, Part::Image(_))) {
                continue;
            }
            if i == last {
                return Err(TranslateError::NoVision);
            }
            for p in parts.iter_mut() {
                if matches!(p, Part::Image(_)) {
                    *p = Part::Text(OMITTED_IMAGE.into());
                }
            }
        }
        Ok(())
    }

    fn messages(&mut self) -> Vec<Value> {
        self.flush_tool_images();
        let mut out = Vec::with_capacity(self.msgs.len() + 1);
        if !self.head.is_empty() {
            out.push(json!({"role": "system", "content": self.head.join("\n\n")}));
        }
        for m in &self.msgs {
            out.push(match m {
                Msg::User(parts) => {
                    if parts.iter().all(|p| matches!(p, Part::Text(_))) {
                        json!({"role": "user", "content": Self::text_of(parts)})
                    } else {
                        let content: Vec<Value> = parts
                            .iter()
                            .map(|p| match p {
                                Part::Text(t) => json!({"type": "text", "text": t}),
                                Part::Image(u) => json!({"type": "image_url", "image_url": {"url": u}}),
                            })
                            .collect();
                        json!({"role": "user", "content": content})
                    }
                }
                Msg::Assistant {
                    content,
                    reasoning,
                    calls,
                } => {
                    let mut o = Map::new();
                    o.insert("role".into(), json!("assistant"));
                    o.insert(
                        "content".into(),
                        content.clone().map(Value::String).unwrap_or(Value::Null),
                    );
                    if let Some(r) = reasoning {
                        o.insert("reasoning_content".into(), json!(r));
                    }
                    if !calls.is_empty() {
                        o.insert("tool_calls".into(), Value::Array(calls.clone()));
                    }
                    Value::Object(o)
                }
                Msg::Tool { call_id, content } => {
                    json!({"role": "tool", "tool_call_id": call_id, "content": content})
                }
            });
        }
        out
    }

    fn tool(&mut self, flat: String, t: &Value) -> Value {
        let mut f = Map::new();
        f.insert("name".into(), json!(flat));
        if let Some(d) = t.get("description").filter(|d| !d.is_null()) {
            f.insert("description".into(), d.clone());
        }
        f.insert(
            "parameters".into(),
            t.get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"})),
        );
        json!({"type": "function", "function": f})
    }

    /// Outils de la demande, avec le serveur MCP de chacun.
    fn tools(&mut self, tools: &[Value]) -> Vec<(Option<String>, Value)> {
        let mut out = Vec::new();
        // Outils qui rendent une image : un modèle qui n'en voit pas les essaie pour rien.
        let blind = !self.ctx.vision;
        for t in tools {
            match str_field(t, "type").unwrap_or("") {
                "function" if blind && str_field(t, "name") == Some("view_image") => {}
                "function" => {
                    let flat = self.names.insert(None, str_field(t, "name").unwrap_or(""));
                    out.push((None, self.tool(flat, t)));
                }
                "namespace" => {
                    let ns = str_field(t, "name").unwrap_or("").to_string();
                    for sub in t
                        .get("tools")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                    {
                        let name = str_field(sub, "name").unwrap_or("");
                        if blind && ns == catalog::OWN && name == "browser_screenshot" {
                            continue;
                        }
                        if str_field(sub, "type") == Some("function") {
                            let flat = self.names.insert(Some(&ns), name);
                            out.push((Some(ns.clone()), self.tool(flat, sub)));
                        } else {
                            self.drop(format!("tool:{}", str_field(sub, "type").unwrap_or("?")));
                        }
                    }
                }
                other => self.drop(format!("tool:{other}")),
            }
        }
        out
    }
}

fn tool_choice(choice: &Value, tools: &[Value], names: &NameMap) -> Value {
    match choice {
        Value::String(s) if matches!(s.as_str(), "auto" | "none" | "required") => choice.clone(),
        Value::Object(o) => {
            let name = o.get("name").and_then(Value::as_str);
            let ns = o.get("namespace").and_then(Value::as_str);
            let exists = name.is_some_and(|n| {
                tools.iter().any(|t| {
                    let flat = t.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
                    names.split(flat) == (ns.map(str::to_string), n.to_string())
                })
            });
            json!(if exists { "required" } else { "auto" })
        }
        _ => json!("auto"),
    }
}

/// Traduit une requête Responses en corps chat/completions.
pub fn to_chat(req: &ResponsesRequest, ctx: &Ctx) -> Result<Translated, TranslateError> {
    if req.stream != Some(true) {
        return Err(TranslateError::StreamRequired);
    }
    if req.previous_response_id.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err(TranslateError::PreviousResponse);
    }
    let mut b = Builder::new(ctx);
    let summary = last_user_text(&req.input).is_some_and(|t| t.trim_start().starts_with(COMPACTION_MARK));
    // Le texte du résumé commence alors comme celui de la conversation : le
    // moteur reprend son cache et ne lit que la consigne.
    let same_head = summary && req.tools.is_empty() && !ctx.kept_tools.is_empty();
    let all = b.tools(if same_head { &ctx.kept_tools } else { &req.tools });
    let (mut tools, announced) = catalog::announce(all);
    if !ctx.any_tool {
        tools.extend(catalog::described(&req.input, &announced));
    }
    if let Some(i) = req.instructions.as_deref().filter(|s| !s.is_empty()) {
        b.head.push(i.to_string());
    }
    match &req.input {
        Input::Text(t) => {
            b.in_head = false;
            b.push_user(vec![Part::Text(t.clone())]);
        }
        Input::Items(items) => {
            for it in items {
                b.item(it)?;
            }
        }
    }
    b.lighten(&tools, summary);
    b.vision_gate()?;
    let messages = b.messages();
    let mut body = Map::new();
    body.insert("model".into(), json!(ctx.model_name));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if !tools.is_empty() {
        if same_head {
            body.insert("tool_choice".into(), json!("none"));
        } else if let Some(c) = &req.tool_choice {
            body.insert("tool_choice".into(), tool_choice(c, &tools, &b.names));
        }
        if let Some(p) = req.parallel_tool_calls {
            body.insert("parallel_tool_calls".into(), json!(p));
        }
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(n) = req.max_output_tokens {
        body.insert("max_tokens".into(), json!(n));
    }
    apply_think(&mut body, req, ctx.think, summary && !(same_head && ctx.think.in_head));
    if let Some(fmt) = req.text.as_ref().and_then(|t| t.get("format")) {
        match str_field(fmt, "type") {
            Some("json_schema") => {
                let mut js = Map::new();
                js.insert(
                    "name".into(),
                    fmt.get("name").cloned().unwrap_or_else(|| json!("output")),
                );
                js.insert("schema".into(), fmt.get("schema").cloned().unwrap_or_else(|| json!({})));
                if let Some(s) = fmt.get("strict") {
                    js.insert("strict".into(), s.clone());
                }
                body.insert(
                    "response_format".into(),
                    json!({"type": "json_schema", "json_schema": js}),
                );
            }
            Some("json_object") => {
                body.insert("response_format".into(), json!({"type": "json_object"}));
            }
            _ => {}
        }
    }
    // Échantillonnage du client (le preset l'emporte ensuite).
    for k in ["temperature", "top_p"] {
        if let Some(v) = req.extra.get(k).filter(|v| v.is_number()) {
            body.insert(k.into(), v.clone());
        }
    }
    let mut body = Value::Object(body);
    sampling::inject(&mut body, &ctx.sampling);
    Ok(Translated {
        body,
        names: b.names,
        dropped: b.dropped,
        announced,
    })
}

/// Lit et traduit un corps brut (erreur `invalid_request_error` si illisible).
pub fn parse_and_translate(raw: &[u8], ctx: &Ctx) -> Result<Translated, TranslateError> {
    let req: ResponsesRequest =
        serde_json::from_slice(raw).map_err(|e| TranslateError::Invalid(format!("JSON illisible : {e}")))?;
    to_chat(&req, ctx)
}
