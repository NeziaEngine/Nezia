use crate::bus::{MAX_BUSES, SendId, SendPosition};
use crate::effect::{EffectId, EffectKind, EffectPosition, EffectTarget};
use crate::entity::EntityId;
use crate::spatial::{AttenuationModel, CURVE_INDEX_NONE};

/// `Command::StopSourceMany` 1 件あたりに詰める最大 ID 数。
///
/// `[EntityId; 32]` = 256 バイトで `UpdateProcessOrder` (`[u32; 64]`) と同等サイズに収まる。
pub const STOP_SOURCE_BATCH_MAX: usize = 32;

/// `Command::SpawnSource` に同梱して送る spatial 初期化パラメータ。
///
/// 旧経路では spawn 後に `SetSourcePriority` / `SetSourceSpatialParams` /
/// `SetSourceDopplerLevel` / `SetSourceAttenuationCurve` を個別 push していたため、
/// 1 ボイスにつき最大 4〜5 コマンドが SPSC リングを消費していた。
/// 本構造体で一括同梱することで spawn = 1 コマンドに固定し、
/// バースト Play 時のリング詰まりを構造的に解消する。
///
/// `enabled = false` のときは `audio_thread` 側でフィールドの大半を無視するが、
/// 既定値 (`Self::NONE`) を素直に書き込むだけのコストなので分岐は最小化している。
#[derive(Debug, Clone, Copy)]
pub struct SpawnSpatialInit {
    /// 3D 空間処理を有効にするか。`false` で 2D ソース (旧 `set_spatial_enabled(0)` 相当)。
    pub enabled: bool,
    pub model: AttenuationModel,
    pub min_distance: f32,
    pub max_distance: f32,
    pub rolloff: f32,
    /// `[0.0, 1.0]`。Unity `AudioSource.dopplerLevel` 互換。
    pub doppler_level: f32,
    /// `AttenuationModel::Custom` のときのみ参照。`CURVE_INDEX_NONE` で未指定。
    pub curve_index: u32,
}

impl SpawnSpatialInit {
    /// 2D ソース用デフォルト (`enabled = false`)。spatial 系プロパティはダミー値。
    pub const NONE: Self = Self {
        enabled: false,
        model: AttenuationModel::InverseDistance,
        min_distance: 1.0,
        max_distance: 500.0,
        rolloff: 1.0,
        doppler_level: 1.0,
        curve_index: CURVE_INDEX_NONE,
    };
}

/// Send の宛先 (Phase 3-3)。コマンド経路で運ばれる識別子。
/// audio thread 側で `Bus` は dense_index、`CompressorSidechain` は EffectId →
/// CompressorWorld dense_index に解決される。
#[derive(Debug, Clone, Copy)]
pub enum SendDestination {
    Bus { dense: u32 },
    CompressorSidechain { effect: EffectId },
}

/// メインスレッドからサウンドスレッドへ送るコマンド。
///
/// リングバッファ経由で送信されるため、すべてのバリアントは
/// 固定サイズかつ `Copy` でなければならない。
/// `UpdateProcessOrder` が `[u32; MAX_BUSES]` を保持するため enum サイズが大きくなるが、
/// これはリアルタイム制約上ヒープ確保を避けるための意図的な設計である。
///
/// 毎フレーム送る「最新値さえ届けばよい」状態（リスナー姿勢・ソース位置）は
/// このコマンド経路ではなく triple buffer 共有メモリ経由で受け渡す。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Copy)]
pub enum Command {
    /// マスター音量を設定する（0.0〜1.0）。マスターバスの gain として処理される。
    SetVolume(f32),
    /// EntityId 付きでソースをスポーンする。すべての再生はこのコマンドを通る。
    ///
    /// メインスレッドが事前発行した EntityId を使うことで、
    /// スポーン後に空間パラメータを EntityId で参照できる。
    /// `priority` / `spatial_init` を同梱することで、spawn 直後の
    /// `SetSourcePriority` / `SetSourceSpatialParams` 等を別コマンドとして送る必要がない。
    SpawnSource {
        id: EntityId,
        audio_buffer_index: u32,
        vol: f32,
        pitch: f32,
        /// 出力先バスの密配列インデックス（メインスレッドで解決済み）。
        output_bus_dense: u32,
        /// ループ再生フラグ。
        looping: bool,
        /// Phase 3-4: 予約再生開始時刻 (絶対 DSP frame)。`0` で即時再生。
        start_dsp_frame: u64,
        /// Voice Virtualization 用優先度 (0..=255、高いほど優先)。既定 128。
        priority: u8,
        /// spawn 時に書き込む spatial 設定。2D ソースは `SpawnSpatialInit::NONE`。
        spatial_init: SpawnSpatialInit,
        /// ボイスが属するエミッターのスロット (位置を持たない音はグローバル = 0)。
        emitter_slot: u32,
    },
    /// サウンドオブジェクト (Clip) を再生する。鳴り方 (バス・ループ・優先度・3D) は
    /// サウンドスレッドが共有の Clip 定義表から読む。世代が一致しなければ発音失敗。
    PlaySound {
        id: EntityId,
        emitter_slot: u32,
        clip_slot: u32,
        clip_generation: u32,
        /// メインが検証して解決したカスタムカーブの index (`CURVE_INDEX_NONE` で未指定)。
        curve_index: u32,
        /// Clip の音量・ピッチに掛ける倍率。
        volume_scale: f32,
        pitch_scale: f32,
        start_dsp_frame: u64,
    },
    /// エミッターを destroy する。ボイスが尽きた時点でサウンドスレッドが解放を通知する。
    /// `stop = true` なら、そのエミッターのボイスをすべて停止する。
    ReleaseEmitter { slot: u32, stop: bool },
    /// エミッターの Source Override を置き換える (`mask = 0` で解除)。
    SetEmitterOverride {
        slot: u32,
        row: crate::emitter::OverrideRow,
    },
    /// すべてのボイスを停止する。
    StopAll,
    /// バスを生成する。EntityId はメインスレッド側で事前計算済み。
    SpawnBus {
        id: EntityId,
        gain: f32,
        /// 出力先バスの密配列インデックス（メインスレッドで解決済み）。
        output_bus_dense: u32,
    },
    /// バスを削除する。
    DespawnBus { id: EntityId },
    /// バスのゲインを設定する。
    SetBusGain { id: EntityId, gain: f32 },
    /// バスのミュートを設定する。
    SetBusMuted { id: EntityId, muted: bool },
    /// バスの出力先を変更する（密配列インデックスで指定）。
    SetBusOutput { id: EntityId, output_bus_dense: u32 },
    /// バスの処理順序を更新する（リーフ→ルート順の密配列インデックス列）。
    UpdateProcessOrder { order: [u32; MAX_BUSES], len: u8 },

    // ── 3D 空間コマンド（個別変更系。毎フレーム系は triple buffer 経由） ──
    /// ソースの距離減衰パラメータを設定する（初期化・変更時のみ）。
    SetSourceSpatialParams {
        id: EntityId,
        model: AttenuationModel,
        min_distance: f32,
        max_distance: f32,
        rolloff: f32,
    },
    // SetSourceSpatialEnabled は live_params の atomic スロット経由に変更されたため削除。
    /// SP-06: リスナーフォーカスを設定する（変更時のみ送信）。
    /// `*_focus_level` は内部で `[0.0, 1.0]` にクランプされる。
    /// 0.0 でフォーカス無効（リスナー位置のみ使用）。
    SetListenerFocus {
        focus_point: [f32; 3],
        distance_focus_level: f32,
        direction_focus_level: f32,
    },
    /// SP-10: ソースの Doppler レベル `[0.0, 1.0]` を設定する。
    /// 0.0 で Doppler 無効、1.0 で完全適用。値域外は内部でクランプされる。
    SetSourceDopplerLevel { id: EntityId, level: f32 },
    /// SP-10: 媒質中の音速 (m/s) を設定する。0 以下は無視される。既定値 343.0。
    SetSoundSpeed { speed: f32 },

    /// Phase 3-1: ソースの Custom Attenuation Curve を curve registry slot で指定する。
    /// `curve_index = u32::MAX` (= `CURVE_INDEX_NONE`) で「カーブ未指定」(`Custom` モデル時に
    /// silent fallback)。`AttenuationModel::Custom` 以外のモデルでは無視される。
    SetSourceAttenuationCurve { id: EntityId, curve_index: u32 },

    /// Phase 3-2: Mixer Snapshot を適用する。サウンドスレッドが registry slot から
    /// Snapshot を引いて `ActiveSnapshot` に展開し、`fade_samples` かけて補間する。
    /// `fade_samples = 0` で即時切替。snapshot_index 解決失敗時は無視。
    ApplySnapshot {
        snapshot_index: u32,
        fade_samples: u64,
    },

    // ── ライブソース制御（spawn 後の挙動変更） ──
    // SetSourceVolume / SetSourcePitch は live_params の atomic スロット経由に変更されたため削除。
    /// ソースの再生位置（フレーム単位）を設定する。
    SeekSource { id: EntityId, frame_offset: f32 },
    /// ソースを一時停止する。
    PauseSource { id: EntityId },
    /// ソースを再開する。
    ResumeSource { id: EntityId },
    /// ソースを停止する（次の update で despawn される）。
    StopSource { id: EntityId },
    /// 複数ソースを 1 コマンドで停止する。
    ///
    /// ステージ終端などで pool 内 N 個の source を一括 stop するときに、
    /// `StopSource` を N 回送ると SPSC リング (`COMMAND_RING_CAPACITY = 128`) が即詰まる。
    /// `[EntityId; STOP_SOURCE_BATCH_MAX]` に詰めることで、N=256 でも 8 コマンドに収まる。
    /// 配列末尾の未使用領域は無視される (`count` が有効件数)。
    StopSourceMany {
        ids: [EntityId; STOP_SOURCE_BATCH_MAX],
        count: u8,
    },
    /// ソースのループフラグを設定する（再生中の動的変更）。
    SetSourceLoop { id: EntityId, looping: bool },
    /// Voice Virtualization 用優先度を設定する。Wwise / ADX2 互換 0..255、**高いほど高優先**。
    SetSourcePriority { id: EntityId, priority: u8 },

    // ── DSP エフェクト (Phase 2-3) ──
    /// 事前発行された EffectId でエフェクトを生成する。
    /// `kind` の論理種別と `algo` の物理アルゴリズム index を渡す。
    /// 初期パラメータは種別ごとに設定後 `SetEffectParam` を発行する。
    SpawnEffect {
        id: EffectId,
        target: EffectTarget,
        kind: EffectKind,
        algo: u8,
        position: EffectPosition,
    },
    /// エフェクトを削除する。
    DespawnEffect { id: EffectId },
    /// エフェクトを enable / disable する (状態は保持、apply_chain でスキップされる)。
    SetEffectEnabled { id: EffectId, enabled: bool },
    /// エフェクトパラメータを設定する。`param` は種別ごとの enum を `as u8` でキャスト。
    SetEffectParam { id: EffectId, param: u8, value: f32 },

    // ── Send (Phase 3-3) ──
    /// バス → バス または バス → Compressor sidechain の Send を追加する。
    /// `id` はメインスレッドが事前発行。`src_dense` は BusWorld dense。
    /// `dst` は `Bus` の場合 BusWorld dense、`CompressorSidechain` の場合 EffectId
    /// (audio thread が CompressorWorld dense に resolve)。サイクル検出 + 容量確認はメインスレッドで完了済み。
    AddSend {
        id: SendId,
        src_dense: u32,
        dst: SendDestination,
        position: SendPosition,
        gain: f32,
    },
    /// Compressor の sidechain 入力を有効/無効にする。`true` で外部 sidechain (Send 経由) を使用、
    /// `false` で自バス内部検波に戻す。
    SetCompressorSidechainEnabled { id: EffectId, enabled: bool },
    /// ソース起点の Send (User-Defined Aux Send / Wwise・FMOD 互換) を追加する。
    /// `src_entity` は対象ソースの EntityId (audio thread が `SourceWorld::resolve` で dense 解決)。
    /// `dst` の解釈は `AddSend` と同じ (`Bus` は dense、`CompressorSidechain` は EffectId)。
    /// SendId プールはバス起点 Send と共通だが、登録先は `SourceWorld::send_*` SoA に分かれる。
    AddSourceSend {
        id: SendId,
        src_entity: EntityId,
        dst: SendDestination,
        position: SendPosition,
        gain: f32,
    },
    /// Send を削除する。
    RemoveSend { id: SendId },
    /// Send の gain を設定する。
    SetSendGain { id: SendId, gain: f32 },
    /// Send のタップ位置 (Pre/Post-Fader) を変更する。
    SetSendPosition { id: SendId, position: SendPosition },
}
