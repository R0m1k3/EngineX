//! Estimation de place : valeurs calculées à la main depuis la formule de
//! `hub::fit` (pas mesurées sur une carte).

use enginex_hub::{
    fit::{CardVram, FitInput, KvType, Verdict, estimate, kv_bytes},
    gguf::GgufMeta,
};

/// 27B fictif : 64 couches, 8 têtes KV, clés/valeurs de 128, vocabulaire 152 064.
fn meta() -> GgufMeta {
    GgufMeta {
        arch: "test".into(),
        block_count: Some(64),
        head_count: Some(64),
        head_count_kv: Some(8),
        embedding_length: Some(5120),
        key_length: Some(128),
        value_length: Some(128),
        vocab_size: Some(152_064),
        ..Default::default()
    }
}

const CARDS: [CardVram; 2] = [
    CardVram {
        total_mib: 16311,
        others_mib: 0,
    },
    CardVram {
        total_mib: 12288,
        others_mib: 0,
    },
];

fn run(ctx: u64, cards: &[CardVram]) -> enginex_hub::fit::FitReport {
    let m = meta();
    estimate(
        &FitInput {
            meta: &m,
            weights_bytes: (16.5 * (1u64 << 30) as f64) as u64,
            mmproj_bytes: 0,
            ctx,
            parallel: 1,
            kv: KvType::Q8_0,
            fit_target_mib: 1024,
            draft_bytes: 0,
            flash_attn: true,
            ubatch: 0,
            mtp: false,
            engram_bytes: 0,
        },
        cards,
    )
}

#[test]
fn kv_formula() {
    // 64 × 8 × 256 × 34/32 = 139 264 octets par jeton.
    assert_eq!(kv_bytes(&meta(), 1, 1, KvType::Q8_0), Some(139_264));
    assert_eq!(kv_bytes(&meta(), 1, 1, KvType::F16), Some(262_144));
    assert_eq!(kv_bytes(&meta(), 65536, 2, KvType::Q4_0), Some(73_728 * 65536 * 2));
    // Sans key_length : embedding / têtes = 80.
    let m = GgufMeta {
        key_length: None,
        value_length: None,
        ..meta()
    };
    assert_eq!(kv_bytes(&m, 1, 1, KvType::F16), Some(64 * 8 * 160 * 2));
}

#[test]
fn verdicts_by_context() {
    let r = run(65536, &CARDS);
    assert_eq!(r.kv_mib, 8704);
    assert_eq!(r.cards[0].need_mib, 16401);
    assert_eq!(r.cards[1].need_mib, 13097);
    // Ne passe qu'en entamant la marge de --fit (1 Gio) sur les deux cartes.
    assert_eq!(r.verdict, Verdict::Tight);
    let r = run(32768, &CARDS);
    assert_eq!((r.cards[0].need_mib, r.cards[1].need_mib), (13919, 11227));
    assert_eq!(r.verdict, Verdict::Fits); // 2e carte à 91 %, marge comprise
    let r = run(16384, &CARDS);
    assert_eq!((r.cards[0].need_mib, r.cards[1].need_mib), (12678, 10292));
    assert_eq!(r.verdict, Verdict::Fits);
}

#[test]
fn others_reduce_available() {
    let busy = [
        CardVram {
            total_mib: 16311,
            others_mib: 4000,
        },
        CARDS[1],
    ];
    let r = run(32768, &busy);
    assert_eq!(r.cards[0].avail_mib, 12311);
    assert_ne!(r.verdict, Verdict::Fits);
}

#[test]
fn unknown_without_metadata_or_cards() {
    let m = GgufMeta {
        block_count: None,
        ..meta()
    };
    let input = FitInput {
        meta: &m,
        weights_bytes: 1,
        mmproj_bytes: 0,
        ctx: 1,
        parallel: 1,
        kv: KvType::F16,
        fit_target_mib: 0,
        draft_bytes: 0,
        flash_attn: true,
        ubatch: 0,
        mtp: false,
        engram_bytes: 0,
    };
    assert_eq!(estimate(&input, &CARDS).verdict, Verdict::Unknown);
    assert_eq!(run(1024, &[]).verdict, Verdict::Unknown);
}

#[test]
fn moe_too_big_offloads_and_draft_counts() {
    // 40 Gio de poids sur 28 Gio de cartes : dense = ne tient pas, MoE =
    // experts en RAM.
    let dense = meta();
    let moe = GgufMeta {
        expert_count: Some(128),
        ..meta()
    };
    let input = |m| FitInput {
        meta: m,
        weights_bytes: 40 << 30,
        mmproj_bytes: 0,
        ctx: 8192,
        parallel: 1,
        kv: KvType::Q8_0,
        fit_target_mib: 1024,
        draft_bytes: 0,
        flash_attn: true,
        ubatch: 0,
        mtp: false,
        engram_bytes: 0,
    };
    assert_eq!(estimate(&input(&dense), &CARDS).verdict, Verdict::NoFit);
    assert_eq!(estimate(&input(&moe), &CARDS).verdict, Verdict::Offload);
    // Le brouillon s'ajoute aux poids.
    let base = run(8192, &CARDS);
    let m = meta();
    let with = estimate(
        &FitInput {
            meta: &m,
            weights_bytes: (16.5 * (1u64 << 30) as f64) as u64,
            mmproj_bytes: 0,
            ctx: 8192,
            parallel: 1,
            kv: KvType::Q8_0,
            fit_target_mib: 1024,
            draft_bytes: 1 << 30,
            flash_attn: true,
            ubatch: 0,
            mtp: false,
            engram_bytes: 0,
        },
        &CARDS,
    );
    let sum = |r: &enginex_hub::fit::FitReport| r.cards.iter().map(|c| c.need_mib).sum::<u64>();
    assert!(
        (1023..=1025).contains(&(sum(&with) - sum(&base))),
        "{} {}",
        sum(&with),
        sum(&base)
    );
}

#[test]
fn flash_attention_off_and_mtp_cost_vram() {
    // Cas réel du 2026-11-19 : sans flash attention, la matrice d'attention
    // (têtes × ubatch × contexte en f32) est réservée sur chaque carte et le
    // modèle déborde sur le processeur.
    let m = meta();
    let input = |fa: bool, mtp: bool, ubatch: u64| FitInput {
        meta: &m,
        weights_bytes: (16.5 * (1u64 << 30) as f64) as u64,
        mmproj_bytes: 0,
        ctx: 32768,
        parallel: 1,
        kv: KvType::Q8_0,
        fit_target_mib: 1024,
        draft_bytes: 0,
        flash_attn: fa,
        ubatch,
        mtp,
        engram_bytes: 0,
    };
    let on = estimate(&input(true, false, 0), &CARDS);
    assert_eq!((on.no_fa_mib, on.cpu_mib), (0, 0));
    assert!(matches!(on.verdict, Verdict::Fits | Verdict::Tight), "{on:?}");
    let off = estimate(&input(false, false, 0), &CARDS);
    // 64 têtes × 512 × 32 768 × 4 octets = 4 Gio par carte.
    assert_eq!(off.no_fa_mib, 4096);
    assert_eq!(off.verdict, Verdict::NoFit);
    assert!(off.cpu_mib > 4000, "{off:?}");
    // MTP : KV d'une couche + tampons de calcul sur la dernière carte.
    let mtp = estimate(&input(true, true, 0), &CARDS);
    assert_eq!(mtp.cards[0].need_mib, on.cards[0].need_mib);
    assert_eq!(mtp.cards[1].need_mib - on.cards[1].need_mib, 68 + 512);
    // Lot physique de 2048 : tampons ×4 et logits ×4.
    let big = estimate(&input(true, false, 2048), &CARDS);
    assert!(big.cards[0].need_mib >= on.cards[0].need_mib + 1536);
}

/// Qwen3.8-27B (qwen35) : 65 blocs dont 1 MTP, attention une couche sur 4,
/// le reste récurrent. Seules 16 + 1 couches ont un cache KV.
#[test]
fn hybrid_counts_only_attention_layers() {
    let m = GgufMeta {
        arch: "qwen35".into(),
        block_count: Some(65),
        head_count: Some(24),
        head_count_kv: Some(4),
        key_length: Some(256),
        value_length: Some(256),
        nextn_predict_layers: Some(1),
        full_attention_interval: Some(4),
        ssm: Some(enginex_hub::gguf::SsmMeta {
            conv_kernel: 4,
            state_size: 128,
            group_count: 16,
            time_step_rank: 48,
            inner_size: 6144,
        }),
        ..Default::default()
    };
    let kv = kv_bytes(&m, 65536, 1, KvType::Q8_0).unwrap();
    let attn = 17 * 4 * 512 * 34 / 32 * 65536;
    let state = 48 * (3 * (6144 + 2 * 16 * 128) + 128 * 6144) * 4;
    assert_eq!(kv, attn + state);
    // ≈ 2,4 Gio au lieu de 8,6 en comptant toutes les couches.
    assert!(kv < 3 << 30);
}

#[test]
fn inkling_mask_on_first_card() {
    let m = GgufMeta {
        arch: "inkling2_loop".into(),
        expert_count: Some(128),
        ..meta()
    };
    let input = |ctx, ubatch| FitInput {
        meta: &m,
        weights_bytes: 8 << 30,
        mmproj_bytes: 0,
        ctx,
        parallel: 1,
        kv: KvType::Q8_0,
        fit_target_mib: 1024,
        draft_bytes: 0,
        flash_attn: true,
        ubatch,
        mtp: false,
        engram_bytes: 0,
    };
    // Relevé réel : -ub 1024 -c 65536 → 20 650 Mio sur CUDA0, plus que la carte.
    let r = estimate(&input(65536, 1024), &CARDS);
    assert_eq!(r.mask_mib, 20608);
    assert_eq!(r.verdict, Verdict::NoFit);
    // Lot de 256 à 32k : ≈ 2,6 Gio, tient.
    let r = estimate(&input(32768, 256), &CARDS);
    assert_eq!(r.mask_mib, 2576);
    assert_eq!(r.verdict, Verdict::Fits);
    // Les autres architectures n'ont pas ce masque.
    assert_eq!(run(65536, &CARDS).mask_mib, 0);
}

#[test]
fn engram_stays_off_the_cards() {
    // Qwen4-35B-A3B UD-IQ2_XXS : 11,06 Gio de modèle + 10,73 Gio d'engram
    // (second fragment), 40 couches dont une sur 4 d'attention (2 têtes KV de
    // 256), le reste en Gated DeltaNet.
    let m = GgufMeta {
        arch: "qwen4exp".into(),
        block_count: Some(41),
        nextn_predict_layers: Some(1),
        full_attention_interval: Some(4),
        head_count: Some(16),
        head_count_kv: Some(2),
        embedding_length: Some(2048),
        key_length: Some(256),
        value_length: Some(256),
        vocab_size: Some(248_320),
        expert_count: Some(256),
        ssm: Some(enginex_hub::gguf::SsmMeta {
            conv_kernel: 4,
            state_size: 128,
            group_count: 16,
            time_step_rank: 32,
            inner_size: 4096,
        }),
        ..Default::default()
    };
    let gib = |g: f64| (g * (1u64 << 30) as f64) as u64;
    let input = |engram| FitInput {
        meta: &m,
        weights_bytes: gib(11.06 + 10.73),
        mmproj_bytes: 0,
        ctx: 262_144,
        parallel: 1,
        kv: KvType::Q8_0,
        fit_target_mib: 1024,
        draft_bytes: 0,
        flash_attn: true,
        ubatch: 0,
        mtp: true,
        engram_bytes: engram,
    };
    let with = estimate(&input(gib(10.73)), &CARDS);
    assert_eq!(with.verdict, Verdict::Fits, "{with:?}");
    assert_eq!(with.engram_mib, 10_987);
    // Compté sur les cartes (avant le correctif) : 256k ne passait pas.
    let without = estimate(&input(0), &CARDS);
    assert_ne!(without.verdict, Verdict::Fits, "{without:?}");
}
