use crate::command::Command;

use super::SoundEngine;

impl SoundEngine {
    /// リスナーの位置・向きを更新する（毎フレーム呼び出す）。
    ///
    /// triple buffer 経由で publish するため、リングバッファ詰まりで失敗しない。
    /// `forward` / `up` はメインスレッドで正規化してから受け渡す。
    pub fn set_listener(&mut self, position: [f32; 3], forward: [f32; 3], up: [f32; 3]) {
        let buf = self.listener_input.input_buffer_mut();
        buf.update(position, forward, up);
        self.listener_input.publish();
    }

    /// SP-10: リスナーの速度ベクトル (m/s) を更新する。Doppler 計算に使用される。
    ///
    /// `set_listener` と同じ triple buffer に乗るため、両者は順序を問わず
    /// 同フレーム内で呼び出して構わない。最後の publish で 1 回まとめて反映される。
    /// 既定値 `[0,0,0]` では Doppler 効果は発生しない。
    pub fn set_listener_velocity(&mut self, velocity: [f32; 3]) {
        let buf = self.listener_input.input_buffer_mut();
        buf.velocity = velocity;
        self.listener_input.publish();
    }

    /// SP-06: リスナーフォーカスを設定する（変更時のみ呼び出す）。
    ///
    /// `focus_point` はワールド空間の補助座標。
    /// `distance_focus_level` / `direction_focus_level` は `[0.0, 1.0]` 範囲で、
    /// それぞれ距離減衰計算とパンニング計算に使う仮想リスナー位置の補間係数。
    /// 0.0 でリスナー位置のみ使用（フォーカス無効）、1.0 でフォーカス点完全採用、
    /// 0.5 で中点。値域外は内部でクランプされる。
    ///
    /// 用途:
    /// - カメラはプレイヤー背後、聴取点はキャラクター寄りに引き寄せる
    /// - 距離はカメラ基準のまま、定位だけキャラクター基準にする（TPS 演出）
    #[must_use]
    pub fn set_listener_focus(
        &mut self,
        focus_point: [f32; 3],
        distance_focus_level: f32,
        direction_focus_level: f32,
    ) -> bool {
        self.queue_command(Command::SetListenerFocus {
            focus_point,
            distance_focus_level,
            direction_focus_level,
        })
    }

    /// SP-10: 媒質中の音速 (m/s) を設定する。0 以下は無視される。既定値 343.0（Unity 互換）。
    ///
    /// 用途例: 水中シーンで 1480 m/s 等に変更すると Doppler 効果が弱まる
    /// （音速が大きいほど同じ相対速度でも周波数偏移が小さくなる）。
    #[must_use]
    pub fn set_sound_speed(&mut self, speed: f32) -> bool {
        self.queue_command(Command::SetSoundSpeed { speed })
    }

    // ── Phase 3-1: Custom Attenuation Curve ──────────────────────────

    /// Custom Attenuation Curve を作成してハンドルを返す。
    ///
    /// `points` は `[0.0, 1.0]` の正規化距離に対応する uniform sample。
    /// 例: `&[1.0, 0.5, 0.0]` で「near=1.0、mid=0.5、far=0.0」の 3 段階。
    /// 内部で 64 サンプル LUT に再サンプリングされる。
    /// `MAX_CURVES` 超過時は `None`。
    #[must_use]
    pub fn create_attenuation_curve(
        &mut self,
        points: &[f32],
    ) -> Option<crate::spatial::AttenuationCurveId> {
        let curve = crate::spatial::AttenuationCurve::from_points(points);
        self.curve_registry.create(curve)
    }

    /// Custom Attenuation Curve を破棄する。
    /// 参照中のソースは `AttenuationModel::Custom` 指定のまま gain 0 (silent) フォールバックする。
    pub fn destroy_attenuation_curve(&mut self, id: crate::spatial::AttenuationCurveId) -> bool {
        self.curve_registry.destroy(id)
    }
}
