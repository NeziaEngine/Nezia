//! Snapshot のデータ表現 + ランタイム補間状態。
//!
//! - `Snapshot`: 不変。ターゲット値の集合 (メインスレッドが builder で構築、registry に登録)。
//! - `ActiveSnapshot`: ミュータブル。サウンドスレッドが保持する進行中の補間状態。
//!   `Snapshot` を apply 時に展開し、各エントリの対象の ID と from / to を持つ。

use crate::bus::{MAX_SENDS, SendId};
use crate::effect::{EffectId, MAX_EFFECTS, MAX_PARAMS_PER_EFFECT};
use crate::entity::EntityId;

/// Snapshot に含めるエフェクト種別 (DSP モジュールの `EffectKind` と 1:1)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SnapshotEffectKind {
    Lpf = 0,
    Hpf = 1,
    Reverb = 2,
    /// Phase 3-3: Compressor。
    Compressor = 3,
    /// Phase 3-5: Parametric / Peaking EQ。
    PeakingEq = 4,
    /// Phase 3-5: 単体 Limiter。
    Limiter = 5,
}

/// バスゲインの target 指定。
#[derive(Debug, Clone, Copy)]
pub struct BusGainEntry {
    pub bus: EntityId,
    pub gain: f32,
}

/// バスミュートの target 指定。bool は `t >= 0.5` でスナップ。
#[derive(Debug, Clone, Copy)]
pub struct BusMutedEntry {
    pub bus: EntityId,
    pub muted: bool,
}

/// Phase 3-3: Send gain の target 指定。dB 空間で線形補間する (バスゲインと同じ)。
#[derive(Debug, Clone, Copy)]
pub struct SendGainEntry {
    pub send: SendId,
    pub gain: f32,
}

/// エフェクトパラメータの target 指定。
/// `param` は `LpfParam` / `HpfParam` / `ReverbParam` の `as u8`。
#[derive(Debug, Clone, Copy)]
pub struct EffectParamEntry {
    pub effect: EffectId,
    pub kind: SnapshotEffectKind,
    pub param: u8,
    pub value: f32,
}

/// 不変 Snapshot。`SnapshotRegistry` 経由でサウンドスレッドへ共有される。
///
/// エントリは `Vec` で持つ (固定長にする利点が薄く、典型的に数十エントリで十分)。
/// サウンドスレッドは apply 時に 1 度だけ全エントリを走査して `ActiveSnapshot`
/// に展開するため、Vec 走査コストはレアパスにしか乗らない。
pub struct Snapshot {
    pub bus_gains: Vec<BusGainEntry>,
    pub bus_muted: Vec<BusMutedEntry>,
    pub effect_params: Vec<EffectParamEntry>,
    /// Phase 3-3: Send gain。
    pub send_gains: Vec<SendGainEntry>,
}

impl Snapshot {
    pub fn new() -> Self {
        Self {
            bus_gains: Vec::new(),
            bus_muted: Vec::new(),
            effect_params: Vec::new(),
            send_gains: Vec::new(),
        }
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Self::new()
    }
}

/// サウンドスレッドが保持する進行中の補間状態。
///
/// `apply_snapshot` 時に `Snapshot` の全エントリを resolve + capture し、
/// SoA レイアウトの `Vec<...>` に展開する。以降 fade 完了まで毎コールバックで
/// 走査して値を BusWorld / LpfWorld / HpfWorld / ReverbWorld に書き戻す。
///
/// **エントリは「対象の ID + from 値キャプチャ済み」の中間表現**。密配列の番号は、フェード中に
/// ほかのバス・エフェクト・ボイスが消えると変わるので持たず、毎コールバック ID から引く。
/// 対象が消えていれば、その項目だけ飛ばす。
/// 元 Snapshot を保持しないため、apply 後は registry から該当 Snapshot が
/// destroy されても影響しない。
pub struct ActiveSnapshot {
    // ── バスゲイン補間 ──
    pub bus_gain_id: Vec<EntityId>,
    /// fade 開始時点のゲイン (= apply 時の現在値)。
    pub bus_gain_from: Vec<f32>,
    /// ターゲットゲイン。
    pub bus_gain_to: Vec<f32>,

    // ── バスミュート (bool) ──
    pub bus_muted_id: Vec<EntityId>,
    /// ターゲット muted 値 (bool 補間ではなく `t >= 0.5` でスナップ)。
    pub bus_muted_to: Vec<bool>,
    /// 適用済みフラグ (二度書きを避ける)。
    pub bus_muted_applied: Vec<bool>,

    // ── エフェクトパラメータ ──
    /// 種別。`SnapshotEffectKind`。
    pub effect_kind: Vec<SnapshotEffectKind>,
    pub effect_id: Vec<EffectId>,
    /// パラメータ index (`LpfParam` 等の `as u8`)。
    pub effect_param: Vec<u8>,
    /// fade 開始時点のパラメータ値。
    pub effect_from: Vec<f32>,
    /// ターゲット値。
    pub effect_to: Vec<f32>,

    // ── Send gain (Phase 3-3) ──
    /// バス起点と source 起点のどちらもありうる。
    pub send_gain_id: Vec<SendId>,
    /// fade 開始時点の send gain。
    pub send_gain_from: Vec<f32>,
    /// ターゲット send gain。
    pub send_gain_to: Vec<f32>,

    // ── fade 進行 ──
    /// fade 全長 (サンプル単位)。0 のときは即時適用 + ActiveSnapshot::clear。
    pub fade_total_samples: u64,
    /// 残り fade サンプル数。0 で完了。
    pub fade_remaining_samples: u64,
    /// 完了を通知する Snapshot (適用時に入れ、完了時に取り出す)。中断されたら `clear` で消える。
    pub completion: Option<super::SnapshotId>,
}

impl ActiveSnapshot {
    /// 同時に有効になりうるエントリの最大数ぶんを確保する。適用はサウンドスレッドで行うので、
    /// 以後は伸ばさない。
    ///
    /// 1 つの Snapshot に同じ対象は 1 回しか入らず (`SnapshotBuilder` が上書きする)、消えた対象は
    /// 適用時に除くので、バス・Send・エフェクトの上限で足りる。
    pub fn with_capacity(max_buses: usize) -> Self {
        let params = MAX_EFFECTS * MAX_PARAMS_PER_EFFECT;
        Self {
            bus_gain_id: Vec::with_capacity(max_buses),
            bus_gain_from: Vec::with_capacity(max_buses),
            bus_gain_to: Vec::with_capacity(max_buses),
            bus_muted_id: Vec::with_capacity(max_buses),
            bus_muted_to: Vec::with_capacity(max_buses),
            bus_muted_applied: Vec::with_capacity(max_buses),
            effect_kind: Vec::with_capacity(params),
            effect_id: Vec::with_capacity(params),
            effect_param: Vec::with_capacity(params),
            effect_from: Vec::with_capacity(params),
            effect_to: Vec::with_capacity(params),
            send_gain_id: Vec::with_capacity(MAX_SENDS),
            send_gain_from: Vec::with_capacity(MAX_SENDS),
            send_gain_to: Vec::with_capacity(MAX_SENDS),
            fade_total_samples: 0,
            fade_remaining_samples: 0,
            completion: None,
        }
    }

    /// 確保済みのバイト数。
    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::memory::vec_cap_bytes;
        vec_cap_bytes(&self.bus_gain_id)
            + vec_cap_bytes(&self.bus_gain_from)
            + vec_cap_bytes(&self.bus_gain_to)
            + vec_cap_bytes(&self.bus_muted_id)
            + vec_cap_bytes(&self.bus_muted_to)
            + vec_cap_bytes(&self.bus_muted_applied)
            + vec_cap_bytes(&self.effect_kind)
            + vec_cap_bytes(&self.effect_id)
            + vec_cap_bytes(&self.effect_param)
            + vec_cap_bytes(&self.effect_from)
            + vec_cap_bytes(&self.effect_to)
            + vec_cap_bytes(&self.send_gain_id)
            + vec_cap_bytes(&self.send_gain_from)
            + vec_cap_bytes(&self.send_gain_to)
    }

    /// 進行中の補間があれば true。
    ///
    /// fade_remaining が 0 でも未書き込みエントリがある場合 (fade_samples=0 の即時適用ケース) は
    /// true を返す必要がある。`tick_snapshot_interpolation` が 1 度呼ばれてターゲット値を書き、
    /// `clear()` で全 Vec が空になった次の callback 以降に false を返す。
    #[inline]
    pub fn is_active(&self) -> bool {
        self.fade_remaining_samples > 0
            || self.completion.is_some()
            || !self.bus_gain_id.is_empty()
            || !self.effect_kind.is_empty()
            || !self.send_gain_id.is_empty()
            || self.has_pending_bool_changes()
    }

    #[inline]
    fn has_pending_bool_changes(&self) -> bool {
        self.bus_muted_applied.iter().any(|&applied| !applied)
    }

    /// 全エントリをクリアする (新しい snapshot apply 時に呼ぶ)。
    pub fn clear(&mut self) {
        self.bus_gain_id.clear();
        self.bus_gain_from.clear();
        self.bus_gain_to.clear();
        self.bus_muted_id.clear();
        self.bus_muted_to.clear();
        self.bus_muted_applied.clear();
        self.effect_kind.clear();
        self.effect_id.clear();
        self.effect_param.clear();
        self.effect_from.clear();
        self.effect_to.clear();
        self.send_gain_id.clear();
        self.send_gain_from.clear();
        self.send_gain_to.clear();
        self.fade_total_samples = 0;
        self.fade_remaining_samples = 0;
        self.completion = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUS: EntityId = EntityId {
        index: 0,
        generation: 0,
    };
    const FX: EffectId = EffectId {
        index: 0,
        generation: 0,
    };

    #[test]
    fn is_active_false_on_empty_snapshot() {
        let active = ActiveSnapshot::with_capacity(4);
        assert!(!active.is_active());
    }

    #[test]
    fn is_active_true_with_bus_gain_entry_even_fade_zero() {
        // fade=0 即時適用ケース: fade_remaining=0 だが bus_gain エントリがあれば
        // tick が呼ばれる必要がある。
        let mut active = ActiveSnapshot::with_capacity(4);
        active.bus_gain_id.push(BUS);
        active.bus_gain_from.push(1.0);
        active.bus_gain_to.push(0.5);
        // fade_total=0, fade_remaining=0 のまま
        assert!(active.is_active());
    }

    #[test]
    fn is_active_true_with_effect_param_entry_even_fade_zero() {
        let mut active = ActiveSnapshot::with_capacity(4);
        active.effect_kind.push(SnapshotEffectKind::Lpf);
        active.effect_id.push(FX);
        active.effect_param.push(0);
        active.effect_from.push(1000.0);
        active.effect_to.push(500.0);
        assert!(active.is_active());
    }

    #[test]
    fn is_active_true_during_fade() {
        let mut active = ActiveSnapshot::with_capacity(4);
        active.fade_total_samples = 100;
        active.fade_remaining_samples = 50;
        assert!(active.is_active());
    }

    #[test]
    fn is_active_false_after_clear() {
        let mut active = ActiveSnapshot::with_capacity(4);
        active.bus_gain_id.push(BUS);
        active.bus_gain_from.push(1.0);
        active.bus_gain_to.push(0.5);
        active.fade_remaining_samples = 100;
        assert!(active.is_active());
        active.clear();
        assert!(!active.is_active());
    }

    #[test]
    fn is_active_true_with_pending_bool() {
        let mut active = ActiveSnapshot::with_capacity(4);
        active.bus_muted_id.push(BUS);
        active.bus_muted_to.push(true);
        active.bus_muted_applied.push(false);
        assert!(active.is_active());
    }
}
