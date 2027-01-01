//! Agent-Venus est un modèle autonome, sans GGUF de référence.
//! Les noms, tailles et empreintes ne proviennent jamais du navigateur.
use super::{CATALOG, FileSpec, LazyLock};
use enginex_hub::{
    gguf::GgufMeta,
    hf::{QuantGroup, RepoInfo},
};

pub const REPO: &str = "Stableapy/Agent-Venus-35BA3B-KF4-QEngine";
pub const REV: &str = "2b637f6ee85448eb7d9110639713a807062c5340";
pub const PACKAGE: &str = "qengine-venus";
pub const ARCH: &str = "qwen4_moe";
pub const QUANT: &str = "KF4";
pub static FILES: LazyLock<Vec<FileSpec>> =
    LazyLock::new(|| serde_json::from_str(include_str!("venus.json")).expect("manifeste Agent-Venus"));

pub fn program_bytes() -> u64 {
    CATALOG[PACKAGE].iter().map(|f| f.size).sum()
}
pub fn model_bytes() -> u64 {
    FILES.iter().map(|f| f.size).sum()
}

pub fn info() -> RepoInfo {
    RepoInfo {
        repo: REPO.into(),
        gated: false,
        base_model: Some("inclusionAI/Agent-Venus-35BA3B".into()),
        groups: vec![QuantGroup {
            quant: QUANT.into(),
            files: FILES.clone(),
            total_size: model_bytes(),
        }],
        mmproj: vec![],
        mtp: vec![],
        dflash: vec![],
    }
}

pub fn meta() -> GgufMeta {
    GgufMeta {
        arch: ARCH.into(),
        name: Some("Agent-Venus-35BA3B KF4".into()),
        size_label: Some("35B-A3B".into()),
        context_length: Some(1048576),
        block_count: Some(40),
        embedding_length: Some(2048),
        expert_count: Some(256),
        expert_used_count: Some(8),
        has_chat_template: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manifest_is_complete_and_confined() {
        let mut names = std::collections::HashSet::new();
        assert_eq!(FILES[0].name, "base.safetensors");
        for f in FILES.iter() {
            assert!(names.insert(f.name.clone()) && !f.name.contains(['/', '\\']) && !f.name.starts_with('.'));
            assert!(f.size > 0 && f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        for i in 0..40 {
            for prefix in ["layer", "experts"] {
                assert!(names.contains(&format!("{prefix}-{i:02}.safetensors")));
            }
        }
        assert!(names.contains("ngram_int8.safetensors"));
        assert_eq!(model_bytes(), 46_160_769_382);
        assert_eq!(program_bytes(), 866_269_083);
    }
}
