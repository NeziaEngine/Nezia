use super::fade::Fade;
use super::world::{EffectKind, EffectPosition, EffectWorld, Owner};
use super::worlds::EffectWorlds;

/// エフェクト適用 System。
///
/// バス / ソースのチェーン (固定長 slot 配列) を二段階 dispatch (`kind` → `algo`) で
/// 1 スロットずつ走査し、対応する種別 World の `apply` を呼ぶ。
///
/// 止めたエフェクトと、いまの設定では音を変えないエフェクト (全開の LPF など) は飛ばす。
/// 切り替わるコールバックでは、段差が出ないよう原音と混ぜながらつなぐ。
pub struct EffectSystem;

impl EffectSystem {
    /// 1 つのチェーン (target/position 指定) に対し、`buf` を in-place 処理する。
    pub fn apply_chain(
        meta: &mut EffectWorld,
        worlds: &mut EffectWorlds,
        chain: &[crate::effect::EffectId],
        buf: &mut [f32],
        channels: usize,
    ) {
        for &eff_id in chain {
            let Some(meta_dense) = meta.resolve(eff_id) else {
                continue;
            };
            let kind = meta.kinds()[meta_dense];
            let algo = meta.algos()[meta_dense];
            let state_index = meta.state_indices()[meta_dense];
            let on = meta.enableds()[meta_dense] && !worlds.is_neutral(kind, state_index);
            let Some(fade) = Fade::next(&mut meta.applied[meta_dense], on) else {
                continue;
            };
            // 二段階 dispatch: kind → algo。Phase 2-3/3-3/3-5 では各種別 1 アルゴリズム (algo == 0) のみ。
            match kind {
                EffectKind::Lpf if algo == 0 => worlds.lpf.apply(state_index, buf, channels, fade),
                EffectKind::Hpf if algo == 0 => worlds.hpf.apply(state_index, buf, channels, fade),
                EffectKind::Reverb if algo == 0 => {
                    worlds.reverb.apply(state_index, buf, channels, fade)
                }
                EffectKind::Compressor if algo == 0 => {
                    worlds.compressor.apply(state_index, buf, channels, fade)
                }
                EffectKind::PeakingEq if algo == 0 => {
                    worlds.peq.apply(state_index, buf, channels, fade)
                }
                EffectKind::Limiter if algo == 0 => {
                    worlds.limiter.apply(state_index, buf, channels, fade)
                }
                _ => {}
            }
        }
    }
}

/// `EffectPosition` を別の語彙で説明する補助 (将来 doc 化用)。
#[allow(dead_code)]
pub(super) fn _owner_marker(_o: Owner, _p: EffectPosition) {}
