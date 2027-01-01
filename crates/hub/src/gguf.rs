//! Lecture des métadonnées d'un fichier GGUF (en-tête et paires clé/valeur),
//! en flux : les poids ne sont jamais lus. Les fichiers viennent d'Internet :
//! toutes les longueurs sont bornées.

use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Read},
    path::Path,
};

use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 4] = b"GGUF";
const MAX_STRING: u64 = 64 << 20;
const MAX_KV: u64 = 1 << 20;
const MAX_ARRAY: u64 = 1 << 27;
/// Tableaux d'entiers gardés en mémoire (têtes KV par couche...) ; au-delà,
/// seule la longueur est retenue.
const KEEP_ARRAY: u64 = 4096;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GgufError {
    #[error("pas un fichier GGUF")]
    NotGguf,
    /// Le flux s'arrête avant la fin des métadonnées : il faut plus d'octets.
    #[error("métadonnées tronquées")]
    Truncated,
    #[error("valeur trop grande : {0}")]
    TooLarge(&'static str),
    #[error("{0}")]
    Io(String),
}

impl From<io::Error> for GgufError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Self::Truncated
        } else {
            Self::Io(e.to_string())
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GgufMeta {
    pub arch: String,
    pub name: Option<String>,
    pub size_label: Option<String>,
    pub file_type: Option<u32>,
    pub context_length: Option<u64>,
    pub block_count: Option<u64>,
    pub embedding_length: Option<u64>,
    pub head_count: Option<u64>,
    pub head_count_kv: Option<u64>,
    /// NemoChonk : les zéros du tableau des têtes KV indiquent les blocs récurrents.
    #[serde(default)]
    pub attention_layers: Option<u64>,
    #[serde(default)]
    pub indexer_key_length: Option<u64>,
    pub key_length: Option<u64>,
    pub value_length: Option<u64>,
    pub sliding_window: Option<u64>,
    pub vocab_size: Option<u64>,
    pub has_chat_template: bool,
    pub split_count: Option<u64>,
    /// MoE : nombre d'experts et experts actifs par jeton (`None` : modèle dense).
    #[serde(default)]
    pub expert_count: Option<u64>,
    #[serde(default)]
    pub expert_used_count: Option<u64>,
    /// Couches MTP (NextN) intégrées au GGUF : `draft-mtp` possible si > 0.
    #[serde(default)]
    pub nextn_predict_layers: Option<u64>,
    /// Plus haut bloc portant le tenseur `blk.N.nextn.eh_proj.weight` (lu dans
    /// la table des tenseurs, tous fragments confondus) : la clé seule ne suffit
    /// pas, certains GGUF la gardent sans les poids MTP.
    #[serde(default)]
    pub mtp_block: Option<u64>,
    /// Modèle hybride (Qwen3-Next, Qwen3.5+) : une couche sur N porte
    /// l'attention (et donc du cache KV), les autres sont récurrentes.
    #[serde(default)]
    pub full_attention_interval: Option<u64>,
    /// État des couches récurrentes (`ssm.*`) : taille fixe par séquence.
    #[serde(default)]
    pub ssm: Option<SsmMeta>,
    /// Table n-gram (« engram » de Qwen4, tenseur `per_layer_token_embd`) :
    /// llama.cpp la garde en RAM et la lit sur disque à la demande, hors VRAM.
    /// Octets du tenseur, tous fragments confondus.
    #[serde(default)]
    pub engram_bytes: Option<u64>,
    /// Début du tenseur engram dans son fichier quand il en est le dernier :
    /// sa taille vient alors de celle du fichier (`with_file_len`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engram_start: Option<u64>,
    /// Embeddings par couche (`embedding_length_per_layer_input`) : le GGUF
    /// peut porter une table engram, à chercher dans tous ses fragments.
    #[serde(default)]
    pub per_layer_embd: bool,
    /// Clés `general.sampling.*` (suffixe → valeur).
    pub sampling: BTreeMap<String, f64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsmMeta {
    pub conv_kernel: u64,
    pub state_size: u64,
    pub group_count: u64,
    pub time_step_rank: u64,
    pub inner_size: u64,
}

#[derive(Clone, Debug)]
enum Value {
    Int(i128),
    Float(f64),
    Bool(bool),
    Str(String),
    /// Tableau : longueur, et les entiers s'il est court.
    Array {
        len: u64,
        ints: Option<Vec<i128>>,
    },
}

impl Value {
    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Int(i) => u64::try_from(*i).ok(),
            Self::Array { ints: Some(v), .. } => v.iter().copied().max().and_then(|m| u64::try_from(m).ok()),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }
}

struct Reader<R> {
    r: Counting<R>,
}

/// Compte les octets lus : la fin de l'en-tête donne le début des poids.
struct Counting<R> {
    r: R,
    n: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let k = self.r.read(buf)?;
        self.n += k as u64;
        Ok(k)
    }
}

impl<R: Read> Reader<R> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], GgufError> {
        let mut b = [0u8; N];
        self.r.read_exact(&mut b)?;
        Ok(b)
    }
    fn u32(&mut self) -> Result<u32, GgufError> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64, GgufError> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn skip(&mut self, n: u64) -> Result<(), GgufError> {
        let copied = io::copy(&mut (&mut self.r).take(n), &mut io::sink())?;
        if copied < n {
            return Err(GgufError::Truncated);
        }
        Ok(())
    }
    fn string_len(&mut self) -> Result<u64, GgufError> {
        let n = self.u64()?;
        if n > MAX_STRING {
            return Err(GgufError::TooLarge("chaîne"));
        }
        Ok(n)
    }
    fn string(&mut self) -> Result<String, GgufError> {
        let n = self.string_len()?;
        let mut buf = Vec::with_capacity(n.min(1 << 16) as usize);
        let got = (&mut self.r).take(n).read_to_end(&mut buf)?;
        if (got as u64) < n {
            return Err(GgufError::Truncated);
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Taille fixe d'un type scalaire, `None` pour chaîne et tableau.
    fn fixed_size(t: u32) -> Result<Option<u64>, GgufError> {
        Ok(match t {
            0 | 1 | 7 => Some(1),
            2 | 3 => Some(2),
            4..=6 => Some(4),
            10..=12 => Some(8),
            8 | 9 => None,
            _ => return Err(GgufError::Io(format!("type de valeur inconnu {t}"))),
        })
    }

    fn scalar(&mut self, t: u32) -> Result<Value, GgufError> {
        Ok(match t {
            0 => Value::Int(self.bytes::<1>()?[0] as i128),
            1 => Value::Int(self.bytes::<1>()?[0] as i8 as i128),
            2 => Value::Int(u16::from_le_bytes(self.bytes()?) as i128),
            3 => Value::Int(i16::from_le_bytes(self.bytes()?) as i128),
            4 => Value::Int(self.u32()? as i128),
            5 => Value::Int(i32::from_le_bytes(self.bytes()?) as i128),
            6 => Value::Float(f32::from_le_bytes(self.bytes()?) as f64),
            7 => Value::Bool(self.bytes::<1>()?[0] != 0),
            10 => Value::Int(self.u64()? as i128),
            11 => Value::Int(i64::from_le_bytes(self.bytes()?) as i128),
            12 => Value::Float(f64::from_le_bytes(self.bytes()?)),
            8 => Value::Str(self.string()?),
            _ => return Err(GgufError::Io(format!("type de valeur inconnu {t}"))),
        })
    }

    fn value(&mut self, t: u32) -> Result<Value, GgufError> {
        if t != 9 {
            return self.scalar(t);
        }
        let et = self.u32()?;
        let len = self.u64()?;
        if len > MAX_ARRAY {
            return Err(GgufError::TooLarge("tableau"));
        }
        let is_int = matches!(et, 0..=5 | 10 | 11);
        if is_int && len <= KEEP_ARRAY {
            let mut ints = Vec::with_capacity(len as usize);
            for _ in 0..len {
                if let Value::Int(i) = self.scalar(et)? {
                    ints.push(i);
                }
            }
            return Ok(Value::Array { len, ints: Some(ints) });
        }
        match Self::fixed_size(et)? {
            Some(sz) => self.skip(sz * len)?,
            None if et == 8 => {
                for _ in 0..len {
                    let n = self.string_len()?;
                    self.skip(n)?;
                }
            }
            None => return Err(GgufError::Io("tableau de tableaux".into())),
        }
        Ok(Value::Array { len, ints: None })
    }
}

/// Lit l'en-tête et les métadonnées d'un flux GGUF.
pub fn parse(r: impl Read) -> Result<GgufMeta, GgufError> {
    let mut rd = Reader {
        r: Counting { r, n: 0 },
    };
    if &rd.bytes::<4>()? != MAGIC {
        return Err(GgufError::NotGguf);
    }
    let version = rd.u32()?;
    if !(2..=3).contains(&version) {
        return Err(GgufError::Io(format!("version GGUF {version} non prise en charge")));
    }
    let tensors = rd.u64()?;
    let kv_count = rd.u64()?;
    if kv_count > MAX_KV {
        return Err(GgufError::TooLarge("nombre de clés"));
    }
    let mut kv: HashMap<String, Value> = HashMap::new();
    for _ in 0..kv_count {
        let key = rd.string()?;
        let t = rd.u32()?;
        let v = rd.value(t)?;
        // Le gabarit de chat peut peser des dizaines de Ko : seule sa présence compte.
        let v = match (key.as_str(), v) {
            ("tokenizer.chat_template", Value::Str(_)) => Value::Bool(true),
            (_, v) => v,
        };
        kv.insert(key, v);
    }
    let mut meta = meta_from(&kv);
    let alignment = kv
        .get("general.alignment")
        .and_then(Value::as_u64)
        .filter(|a| *a > 0)
        .unwrap_or(32);
    // Table des tenseurs : noms et décalages. Un flux coupé ici (en-tête
    // partiel lu sur HF) laisse simplement `mtp_block` et l'engram inconnus.
    if let Ok(t) = scan_tensors(&mut rd, tensors) {
        meta.mtp_block = t.mtp_block;
        if let Some(start) = t.engram {
            // Taille = écart jusqu'au tenseur suivant ; dernier du fichier :
            // jusqu'à la fin, connue avec la taille du fichier.
            match t.offsets.iter().copied().filter(|o| *o > start).min() {
                Some(next) => meta.engram_bytes = Some(next - start),
                None => meta.engram_start = Some(rd.r.n.div_ceil(alignment) * alignment + start),
            }
        }
    }
    Ok(meta)
}

/// Tenseur de la table n-gram (« engram » de Qwen4).
pub const ENGRAM_TENSOR: &str = "per_layer_token_embd.weight";

struct Tensors {
    mtp_block: Option<u64>,
    /// Décalage du tenseur engram dans la zone des poids.
    engram: Option<u64>,
    offsets: Vec<u64>,
}

fn scan_tensors<R: Read>(rd: &mut Reader<R>, tensors: u64) -> Result<Tensors, GgufError> {
    let mut t = Tensors {
        mtp_block: None,
        engram: None,
        offsets: Vec::new(),
    };
    for _ in 0..tensors.min(MAX_KV) {
        let name = rd.string()?;
        let dims = rd.u32()?;
        if dims > 8 {
            return Err(GgufError::TooLarge("dimensions de tenseur"));
        }
        rd.skip(u64::from(dims) * 8 + 4)?;
        let offset = rd.u64()?;
        t.offsets.push(offset);
        if name == ENGRAM_TENSOR {
            t.engram = Some(offset);
        }
        let n = name
            .strip_prefix("blk.")
            .and_then(|r| r.strip_suffix(".nextn.eh_proj.weight"))
            .and_then(|n| n.parse::<u64>().ok());
        if let Some(n) = n {
            t.mtp_block = t.mtp_block.max(Some(n));
        }
    }
    Ok(t)
}

impl GgufMeta {
    /// Complète la taille de l'engram, dernier tenseur de son fichier, avec
    /// la taille de ce fichier.
    pub fn with_file_len(mut self, len: u64) -> Self {
        if self.engram_bytes.is_none()
            && let Some(start) = self.engram_start
        {
            self.engram_bytes = len.checked_sub(start).filter(|b| *b > 0);
        }
        self
    }

    /// Octets de poids chargés sur les cartes : tout le GGUF sauf l'engram.
    pub fn gpu_weights(&self, file_bytes: u64) -> u64 {
        file_bytes.saturating_sub(self.engram_bytes.unwrap_or(0))
    }

    /// Brouillon de la famille DFlash (DFlash2, DSpark... compris) : il lit les
    /// couches du modèle qu'il accélère et ne répond pas seul.
    pub fn is_dflash(&self) -> bool {
        self.arch == "dflash"
    }

    /// MTP utilisable : la clé `nextn_predict_layers` ET le tenseur du dernier
    /// bloc (même règle que Loki).
    pub fn has_mtp(&self) -> bool {
        self.nextn_predict_layers.is_some() && self.block_count.is_some_and(|b| b > 0 && self.mtp_block == Some(b - 1))
    }
}

/// Métadonnées d'un modèle en plusieurs fragments : celles du premier, la
/// table des tenseurs de tous.
pub fn read_shards(paths: &[std::path::PathBuf]) -> Result<GgufMeta, GgufError> {
    let first = paths.first().ok_or_else(|| GgufError::Io("aucun fichier".into()))?;
    let mut meta = read_file(first)?;
    for p in &paths[1..] {
        if let Ok(m) = read_file(p) {
            meta.mtp_block = meta.mtp_block.max(m.mtp_block);
            if let Some(b) = m.engram_bytes {
                meta.engram_bytes = Some(meta.engram_bytes.unwrap_or(0) + b);
            }
        }
    }
    Ok(meta)
}

/// Lit les métadonnées d'un fichier local.
pub fn read_file(path: &Path) -> Result<GgufMeta, GgufError> {
    let f = std::fs::File::open(path).map_err(|e| GgufError::Io(e.to_string()))?;
    let len = f.metadata().map_err(|e| GgufError::Io(e.to_string()))?.len();
    Ok(parse(io::BufReader::with_capacity(1 << 20, f))?.with_file_len(len))
}

fn meta_from(kv: &HashMap<String, Value>) -> GgufMeta {
    let s = |k: &str| match kv.get(k) {
        Some(Value::Str(v)) => Some(v.clone()),
        _ => None,
    };
    let arch = s("general.architecture").unwrap_or_default();
    let a = |suffix: &str| kv.get(&format!("{arch}.{suffix}")).and_then(Value::as_u64);
    let attention_layers = match kv.get("nemochonk.attention.head_count_kv") {
        Some(Value::Array { ints: Some(heads), len })
            if arch == "nemochonk" && Some(*len) == a("block_count") && heads.iter().all(|n| matches!(*n, 0 | 1)) =>
        {
            Some(heads.iter().filter(|n| **n != 0).count() as u64)
        }
        _ => None,
    };
    let sampling = kv
        .iter()
        .filter_map(|(k, v)| Some((k.strip_prefix("general.sampling.")?.to_string(), v.as_f64()?)))
        .collect();
    GgufMeta {
        name: s("general.name"),
        size_label: s("general.size_label"),
        file_type: kv.get("general.file_type").and_then(Value::as_u64).map(|v| v as u32),
        context_length: a("context_length"),
        block_count: a("block_count"),
        embedding_length: a("embedding_length"),
        head_count: a("attention.head_count"),
        head_count_kv: a("attention.head_count_kv"),
        attention_layers,
        indexer_key_length: a("attention.indexer.key_length"),
        key_length: a("attention.key_length"),
        value_length: a("attention.value_length"),
        sliding_window: a("attention.sliding_window"),
        vocab_size: match kv.get("tokenizer.ggml.tokens") {
            Some(Value::Array { len, .. }) => Some(*len),
            _ => None,
        },
        has_chat_template: matches!(kv.get("tokenizer.chat_template"), Some(Value::Bool(true))),
        split_count: kv.get("split.count").and_then(Value::as_u64),
        expert_count: a("expert_count").filter(|n| *n > 0),
        expert_used_count: a("expert_used_count").filter(|n| *n > 0),
        nextn_predict_layers: a("nextn_predict_layers").filter(|n| *n > 0),
        mtp_block: None,
        engram_bytes: None,
        engram_start: None,
        per_layer_embd: a("embedding_length_per_layer_input").is_some(),
        full_attention_interval: a("full_attention_interval").filter(|n| *n > 1),
        ssm: (|| {
            Some(SsmMeta {
                conv_kernel: a("ssm.conv_kernel")?,
                state_size: a("ssm.state_size")?,
                group_count: a("ssm.group_count").unwrap_or(1),
                time_step_rank: a("ssm.time_step_rank").unwrap_or(1),
                inner_size: a("ssm.inner_size")?,
            })
        })(),
        sampling,
        arch,
    }
}

/// Projecteur de vision (mmproj) : architecture `clip`, ou « mmproj » dans le nom.
pub fn is_mmproj(meta: &GgufMeta, file_name: &str) -> bool {
    meta.arch == "clip"
        || file_name
            .rsplit('/')
            .next()
            .is_some_and(|n| n.to_ascii_lowercase().contains("mmproj"))
}
