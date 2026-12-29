//! SoundEngine を所有する専用スレッドと、そこへ要求を送る `EngineHandle`。
//!
//! `SoundEngine` は cpal の `Stream` を保持するため `!Send` であり、tonic の
//! マルチスレッド runtime をまたいで共有できない。そこで **1 本の専用スレッドが
//! SoundEngine を排他所有**し、gRPC ハンドラは crossbeam channel 経由で要求を送る。
//! 応答は tokio の oneshot で非同期に受け取る。
//!
//! これは daemon CONCEPT.md「ステートフル長寿命 SoundEngine」を、スレッド境界の
//! 制約 (リアルタイムオーディオ + !Send) と両立させる最小構成である。

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration;

use crossbeam_channel::{RecvTimeoutError, Sender, unbounded};
use nezia_core::{
    AttenuationCurveId, BufferId, ClipSpatial, EmitterOverride, EngineConfig, EntityId,
    LoadOptions, Notification, PlayingId, SoundEngine, SoundId,
};
use tokio::sync::{broadcast, oneshot};

use crate::mixer::{self, MixerState};
use crate::proto::v1::{ClipParams, MixerDef};

/// preview ボイスの発音優先度。単発試聴なので中庸の固定値で十分。
const PREVIEW_PRIORITY: u8 = 128;

/// SoundEngine スレッドが要求を取りこぼさず処理しつつ、合間に `poll_notifications()` を
/// 回すためのポーリング間隔。
const POLL_INTERVAL: Duration = Duration::from_millis(16);

/// イベント配信 broadcast チャネルの容量。preview 用途のイベント頻度
/// (ソース停止・エラー通知) に対して十分な余裕を持たせる。溢れた場合、
/// 遅い購読者は古いイベントを取りこぼす (Lagged) が配信自体は止まらない。
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// エンジンスレッドへの要求。応答は同梱した oneshot で返す。
enum EngineRequest {
    /// デコード済みのバッファを登録する。
    AddBuffer {
        buffer: nezia_core::AudioBuffer,
        reply: oneshot::Sender<Result<BufferId, String>>,
    },
    LoadStreaming {
        path: String,
        /// ストリーミング時のリング容量目安 (秒)。0 以下 = core 既定 (1.0)。
        buffer_seconds: f32,
        reply: oneshot::Sender<Result<BufferId, String>>,
    },
    Play {
        buffer: BufferId,
        volume: f32,
        pitch: f32,
        looping: bool,
        /// 出力先バスの論理名。`None` = Master 直結。
        bus: Option<String>,
        /// Clip-centric パラメータ (優先度 / 3D / エフェクト / Send)。
        clip: Option<ClipParams>,
        reply: oneshot::Sender<PlayReply>,
    },
    Stop {
        source: PlayingId,
        reply: oneshot::Sender<bool>,
    },
    StopAll {
        reply: oneshot::Sender<bool>,
    },
    LoadMixer {
        def: MixerDef,
        reply: oneshot::Sender<Result<Vec<(String, EntityId)>, String>>,
    },
    CreateContainer {
        children: Vec<BufferId>,
        reply: oneshot::Sender<Option<SoundId>>,
    },
    PlayContainer {
        container: SoundId,
        volume: f32,
        pitch: f32,
        looping: bool,
        bus: Option<String>,
        reply: oneshot::Sender<PlayReply>,
    },
    DestroyContainer {
        container: SoundId,
        reply: oneshot::Sender<bool>,
    },
}

/// Play の結果。バス名解決の失敗を spawn 失敗と区別する。
pub enum PlayReply {
    /// spawn 結果 (`None` = 無効バッファ / ボイス上限)。
    Source(Option<PlayingId>),
    /// 指定されたバス名が現在のミキサーに存在しない。
    UnknownBus,
    /// ClipParams の適用に失敗した (不正なエフェクト種別 / 未知の send 先など)。
    /// spawn 済みソースは巻き戻し済み。
    ClipInvalid(String),
}

/// `EngineHandle` 経由の操作で起こりうる失敗。
#[derive(Debug)]
pub enum EngineError {
    /// エンジンスレッドが消失した (init 失敗後の異常終了など)。
    Disconnected,
    /// ロード失敗 (ファイル不在 / デコード不能など)。core からのメッセージを保持する。
    Load(String),
    /// リクエスト内容の検証エラー (LoadMixer の不正構成など)。
    Invalid(String),
}

/// gRPC ハンドラが保持する、エンジンスレッドへの送信ハンドル。
///
/// `Sender` は Send + Sync + Clone なので tonic service (`&self` 共有) から安全に使える。
#[derive(Clone)]
pub struct EngineHandle {
    tx: Sender<EngineRequest>,
    events: broadcast::Sender<Notification>,
}

impl EngineHandle {
    /// エンジンイベントの購読を開始する。購読開始以降のイベントのみが届く。
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<Notification> {
        self.events.subscribe()
    }

    /// オーディオファイルをロードする。デコードは別のスレッドで行い、エンジンを待たせない。
    pub async fn load(&self, path: String, options: LoadOptions) -> Result<BufferId, EngineError> {
        let buffer = tokio::task::spawn_blocking(move || {
            nezia_core::load_with(path, options).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| EngineError::Load(format!("load task panicked: {e}")))?
        .map_err(EngineError::Load)?;
        self.request_buffer(|reply| EngineRequest::AddBuffer { buffer, reply })
            .await
    }

    /// ストリーミングバッファ (フルデコードなし・即応答) としてロードする。
    pub async fn load_streaming(
        &self,
        path: String,
        buffer_seconds: f32,
    ) -> Result<BufferId, EngineError> {
        self.request_buffer(|reply| EngineRequest::LoadStreaming {
            path,
            buffer_seconds,
            reply,
        })
        .await
    }

    async fn request_buffer(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<BufferId, String>>) -> EngineRequest,
    ) -> Result<BufferId, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(request(reply))
            .map_err(|_| EngineError::Disconnected)?;
        match rx.await {
            Ok(Ok(id)) => Ok(id),
            Ok(Err(msg)) => Err(EngineError::Load(msg)),
            Err(_) => Err(EngineError::Disconnected),
        }
    }

    /// ボイスを再生する。`bus` はミキサーの論理名 (`None` = Master 直結)。
    pub async fn play(
        &self,
        buffer: BufferId,
        volume: f32,
        pitch: f32,
        looping: bool,
        bus: Option<String>,
        clip: Option<ClipParams>,
    ) -> Result<PlayReply, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::Play {
                buffer,
                volume,
                pitch,
                looping,
                bus,
                clip,
                reply,
            })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await.map_err(|_| EngineError::Disconnected)
    }

    /// ミキサー構成を一括ロードする。成功時は (論理名, ハンドル) の生成順リスト。
    /// 検証エラーは `EngineError::Invalid` で返る。
    pub async fn load_mixer(&self, def: MixerDef) -> Result<Vec<(String, EntityId)>, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::LoadMixer { def, reply })
            .map_err(|_| EngineError::Disconnected)?;
        match rx.await {
            Ok(Ok(buses)) => Ok(buses),
            Ok(Err(msg)) => Err(EngineError::Invalid(msg)),
            Err(_) => Err(EngineError::Disconnected),
        }
    }

    /// Random Container を生成する。`None` = 子が無効 or 容量上限。
    pub async fn create_container(
        &self,
        children: Vec<BufferId>,
    ) -> Result<Option<SoundId>, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::CreateContainer { children, reply })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await.map_err(|_| EngineError::Disconnected)
    }

    /// Container から子を 1 つ選んで再生する。
    pub async fn play_container(
        &self,
        container: SoundId,
        volume: f32,
        pitch: f32,
        looping: bool,
        bus: Option<String>,
    ) -> Result<PlayReply, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::PlayContainer {
                container,
                volume,
                pitch,
                looping,
                bus,
                reply,
            })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await.map_err(|_| EngineError::Disconnected)
    }

    /// Container を破棄する。
    pub async fn destroy_container(&self, container: SoundId) -> Result<bool, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::DestroyContainer { container, reply })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await.map_err(|_| EngineError::Disconnected)
    }

    /// 指定ハンドルの再生 (Playing) を停止する。戻り値はコマンド受理可否。
    pub async fn stop(&self, source: PlayingId) -> Result<bool, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::Stop { source, reply })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await.map_err(|_| EngineError::Disconnected)
    }

    /// すべてのボイスを停止する。
    pub async fn stop_all(&self) -> Result<bool, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::StopAll { reply })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await.map_err(|_| EngineError::Disconnected)
    }
}

/// オーサリング用の設定。どのプロジェクトのミキサーも試聴できるよう、バスとエフェクトの上限は
/// ゲーム向けの既定より大きくする。
fn authoring_config() -> EngineConfig {
    EngineConfig {
        max_buses: 64,
        max_reverbs: 16,
        max_compressors: 16,
        ..EngineConfig::default()
    }
}

/// エンジンスレッドを起動し、初期化完了を待ってから `EngineHandle` を返す。
///
/// `SoundEngine::with_config()` (cpal デバイス確保) はスレッド内で行う。初期化失敗は
/// `io::Error` として呼出側へ伝える。
pub fn spawn() -> io::Result<EngineHandle> {
    let (tx, rx) = unbounded::<EngineRequest>();
    let (events_tx, _) = broadcast::channel::<Notification>(EVENT_CHANNEL_CAPACITY);
    // 初期化結果をメインスレッドへ返すための一回限りチャネル。
    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    let sink_tx = events_tx.clone();
    // クリップエフェクト回収用の購読。spawn 時点で subscribe しておくことで
    // 最初の Play より前のイベントも取りこぼさない。
    let reaper_rx = events_tx.subscribe();
    std::thread::Builder::new()
        .name("nezia-engine".into())
        .spawn(move || {
            let mut engine = match SoundEngine::with_config(authoring_config()) {
                Ok(mut engine) => {
                    // 購読者ごとに種類を選べるよう、エンジンではすべての種類を出す
                    // (絞り込みは配信側、`service.rs`)。プレビュー用途なのでボイスは少ない。
                    for kind in nezia_core::NotificationKind::ALL {
                        engine.set_notification_enabled(kind, true);
                    }
                    let _ = init_tx.send(Ok(()));
                    engine
                }
                Err(err) => {
                    let _ = init_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let master = engine.master_bus();
            run_loop(&mut engine, master, &rx, &sink_tx, reaper_rx);
        })?;

    match init_rx.recv() {
        Ok(Ok(())) => Ok(EngineHandle {
            tx,
            events: events_tx,
        }),
        Ok(Err(msg)) => Err(io::Error::other(msg)),
        Err(_) => Err(io::Error::other("engine thread exited during init")),
    }
}

/// エンジンスレッドの本体ループ。要求処理と `poll_notifications()` を交互に回す。
/// ロード済みミキサーの状態 (`MixerState`) はこのループのローカルとして所有する。
fn run_loop(
    engine: &mut SoundEngine,
    master: EntityId,
    rx: &crossbeam_channel::Receiver<EngineRequest>,
    sink_tx: &broadcast::Sender<Notification>,
    mut despawn_rx: broadcast::Receiver<Notification>,
) {
    // poll_notifications が取り出した全通知を broadcast へ横流しする。
    // send は購読者ゼロだと Err を返すが、それは正常 (誰も聴いていないだけ)。
    let poll = |engine: &mut SoundEngine| {
        engine.poll_notifications(|n| {
            let _ = sink_tx.send(n);
        });
    };
    let mut mixer_state: Option<MixerState> = None;
    let mut res = Resources::default();
    loop {
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(req) => {
                handle(engine, master, &mut mixer_state, &mut res, req);
                // 終了したソースのスロット回収 / コールバック処理。
                poll(engine);
            }
            Err(RecvTimeoutError::Timeout) => poll(engine),
            // 全 Sender が drop された (daemon 終了) → ループを抜けてエンジンを破棄。
            Err(RecvTimeoutError::Disconnected) => break,
        }
        reap_clip_resources(engine, &mut res, &mut despawn_rx);
    }
}

/// エンジンスレッドが持つ、再生のために登録した資源。
#[derive(Default)]
struct Resources {
    /// Play が 1 回ごとに登録した Clip (と Custom Curve)。ボイスの終了で解除する。
    play_clips: HashMap<PlayingId, (SoundId, Option<AttenuationCurveId>)>,
    /// CreateContainer が登録した Random Container と、その子の Clip。
    containers: HashMap<SoundId, Vec<SoundId>>,
    /// streaming としてロードした BufferId の集合。Play 時に先頭シークと
    /// ループフラグ設定 (worker 責務のため source looping と別系統) を行う。
    streaming_buffers: HashSet<BufferId>,
}

/// Play の要求から core の Clip 定義を組み立てる。カスタムカーブを作った場合はそれも返す
/// (登録の解除と一緒に破棄する)。
///
/// proto3 のゼロ値と実用デフォルトのずれをここで吸収する:
/// - priority 0 はデフォルト 128 として扱う (proto コメントに明記)
/// - min/max_distance / rolloff の 0 は core のデフォルト値に置き換える
fn clip_params(
    engine: &mut SoundEngine,
    buffer: BufferId,
    looping: bool,
    bus: EntityId,
    clip: Option<&ClipParams>,
) -> (nezia_core::ClipParams, Option<AttenuationCurveId>) {
    let mut p = nezia_core::ClipParams {
        looping,
        output_bus: Some(bus),
        ..nezia_core::ClipParams::new(buffer)
    };
    let Some(clip) = clip else {
        return (p, None);
    };
    p.priority = if clip.priority == 0 {
        PREVIEW_PRIORITY
    } else {
        clip.priority.min(255) as u8
    };
    let mut curve = None;
    if let Some(s) = &clip.spatial {
        use crate::proto::v1::AttenuationModel as ProtoModel;
        use nezia_core::AttenuationModel;
        // Custom はカーブ生成に成功した場合のみ有効化する。制御点不足
        // (2 点未満) や MAX_CURVES 枯渇時は InverseDistance へフォールバック
        // (エラーで再生を止めるほどのことではない)。
        let model = match ProtoModel::try_from(s.model) {
            Ok(ProtoModel::None) => AttenuationModel::None,
            Ok(ProtoModel::Linear) => AttenuationModel::Linear,
            Ok(ProtoModel::Exponential) => AttenuationModel::Exponential,
            Ok(ProtoModel::Custom) if s.curve_points.len() >= 2 => {
                match engine.create_attenuation_curve(&s.curve_points) {
                    Some(id) => {
                        curve = Some(id);
                        AttenuationModel::Custom
                    }
                    None => AttenuationModel::InverseDistance,
                }
            }
            _ => AttenuationModel::InverseDistance,
        };
        let or = |v: f32, d: f32| if v > 0.0 { v } else { d };
        p.spatial = Some(ClipSpatial {
            model,
            min_distance: or(s.min_distance, 1.0),
            max_distance: or(s.max_distance, 500.0),
            rolloff: or(s.rolloff, 1.0),
            doppler_level: s.doppler_level.clamp(0.0, 1.0),
            curve,
            // 試聴ではエミッターに位置も向きも無いので、コーンは効かない。
            cone: None,
        });
    }
    (p, curve)
}

/// 終了したボイスのために登録した Clip とカーブを解除する。
///
/// 通知 → broadcast 経由で `EventEnded` を受け取る。broadcast が Lagged した場合
/// (容量 256 超のバースト) は取りこぼす可能性があるが、preview 用途の
/// イベントレートでは実質発生しない。
fn reap_clip_resources(
    engine: &mut SoundEngine,
    res: &mut Resources,
    despawn_rx: &mut broadcast::Receiver<Notification>,
) {
    loop {
        match despawn_rx.try_recv() {
            Ok(Notification::EventEnded { playing }) => {
                if let Some((sound, curve)) = res.play_clips.remove(&playing) {
                    release_clip(engine, sound, curve);
                }
            }
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => break, // Empty / Closed
        }
    }
}

fn release_clip(engine: &mut SoundEngine, sound: SoundId, curve: Option<AttenuationCurveId>) {
    let _ = engine.unregister_sound(sound);
    if let Some(c) = curve {
        let _ = engine.destroy_attenuation_curve(c);
    }
}

fn resolve_bus(
    master: EntityId,
    mixer_state: Option<&MixerState>,
    bus: Option<&str>,
) -> Option<EntityId> {
    match bus {
        None | Some("") => Some(master),
        Some(name) => mixer_state.and_then(|m| m.resolve(name)),
    }
}

fn handle(
    engine: &mut SoundEngine,
    master: EntityId,
    mixer_state: &mut Option<MixerState>,
    res: &mut Resources,
    req: EngineRequest,
) {
    match req {
        EngineRequest::AddBuffer { buffer, reply } => {
            let _ = reply.send(Ok(engine.add_buffer(buffer)));
        }
        EngineRequest::LoadStreaming {
            path,
            buffer_seconds,
            reply,
        } => {
            let opts = nezia_core::StreamingOpts {
                buffer_seconds: if buffer_seconds > 0.0 {
                    buffer_seconds
                } else {
                    nezia_core::StreamingOpts::default().buffer_seconds
                },
            };
            let result = engine
                .load_streaming(&path, opts)
                .map_err(|e| e.to_string())
                .inspect(|id| {
                    res.streaming_buffers.insert(*id);
                });
            let _ = reply.send(result);
        }
        EngineRequest::Play {
            buffer,
            volume,
            pitch,
            looping,
            bus,
            clip,
            reply,
        } => {
            // バス名の解決。未指定は Master、指定はロード済みミキサーから引く。
            let Some(target_bus) = resolve_bus(master, mixer_state.as_ref(), bus.as_deref()) else {
                let _ = reply.send(PlayReply::UnknownBus);
                return;
            };
            // streaming バッファはリングが単一消費で前回再生の続きから読まれるため、
            // 再生のたびに先頭へシークする。ループも worker 責務 (EOF 巻き戻し) の
            // ため、source looping とは別にバッファ側フラグを毎回同期する。
            if res.streaming_buffers.contains(&buffer) {
                engine.seek_streaming(buffer, 0);
                engine.set_streaming_loop(buffer, looping);
            }
            // 要求ごとに Clip を登録して鳴らし、ボイスの終了で解除する (preview は再生のたびに
            // 鳴り方が違うので、使い回しはしない)。
            let (mut params, curve) =
                clip_params(engine, buffer, looping, target_bus, clip.as_ref());
            if let Some(clip) = clip.as_ref()
                && let Err(msg) = mixer::clip_chain(clip, mixer_state.as_ref(), &mut params)
            {
                if let Some(c) = curve {
                    let _ = engine.destroy_attenuation_curve(c);
                }
                let _ = reply.send(PlayReply::ClipInvalid(msg));
                return;
            }
            let Some(sound) = engine.register_clip(&params) else {
                if let Some(c) = curve {
                    let _ = engine.destroy_attenuation_curve(c);
                }
                let _ = reply.send(PlayReply::Source(None));
                return;
            };
            let global = engine.global_emitter();
            let handle = engine.play_sound(sound, global, volume, pitch);
            match handle {
                Some(voice) => {
                    res.play_clips.insert(voice, (sound, curve));
                }
                None => release_clip(engine, sound, curve),
            }
            let _ = reply.send(PlayReply::Source(handle));
        }
        EngineRequest::Stop { source, reply } => {
            let _ = reply.send(engine.stop_playing(source, 0.0));
        }
        EngineRequest::StopAll { reply } => {
            let _ = reply.send(engine.stop_all());
        }
        EngineRequest::CreateContainer { children, reply } => {
            // 子のバッファごとに既定の Clip を登録し、それを子に持つ Random Container を作る。
            let params: Vec<_> = children
                .iter()
                .map(|&b| nezia_core::ClipParams::new(b))
                .collect();
            let clips: Option<Vec<SoundId>> = engine.register_clips(&params).into_iter().collect();
            let container = clips.as_ref().and_then(|c| {
                let id = engine.register_random(c)?;
                res.containers.insert(id, c.clone());
                Some(id)
            });
            if container.is_none() {
                for c in clips.into_iter().flatten() {
                    let _ = engine.unregister_sound(c);
                }
            }
            let _ = reply.send(container);
        }
        EngineRequest::PlayContainer {
            container,
            volume,
            pitch,
            looping,
            bus,
            reply,
        } => {
            let Some(target_bus) = resolve_bus(master, mixer_state.as_ref(), bus.as_deref()) else {
                let _ = reply.send(PlayReply::UnknownBus);
                return;
            };
            if !res.containers.contains_key(&container) {
                let _ = reply.send(PlayReply::Source(None));
                return;
            }
            // ループと出力バスは再生ごとに違うので、この再生だけのエミッターに上書きとして載せ、
            // 鳴らしたらすぐ破棄する (ボイスは最後まで鳴る。撃ちっぱなしの再生)。
            let Some(emitter) = engine.create_emitter() else {
                let _ = reply.send(PlayReply::Source(None));
                return;
            };
            let over = EmitterOverride {
                looping: Some(looping),
                output_bus: Some(target_bus),
                ..Default::default()
            };
            let handle = if engine.set_emitter_override(emitter, &over) {
                engine.play_sound(container, emitter, volume, pitch)
            } else {
                None
            };
            let _ = engine.destroy_emitter(emitter, false);
            let _ = reply.send(PlayReply::Source(handle));
        }
        EngineRequest::DestroyContainer { container, reply } => {
            let ok = match res.containers.remove(&container) {
                Some(children) => {
                    let ok = engine.unregister_sound(container);
                    for c in children {
                        let _ = engine.unregister_sound(c);
                    }
                    ok
                }
                None => false,
            };
            let _ = reply.send(ok);
        }
        EngineRequest::LoadMixer { def, reply } => {
            // 再ロード: 既存構成を破棄してから構築する (hot reload は 0.2.0 非対応)。
            if let Some(prev) = mixer_state.take() {
                mixer::destroy_mixer(engine, prev);
            }
            let result = match mixer::build_mixer(engine, &def) {
                Ok(state) => {
                    let buses = state.named_buses().to_vec();
                    *mixer_state = Some(state);
                    Ok(buses)
                }
                Err(msg) => Err(msg),
            };
            let _ = reply.send(result);
        }
    }
}
