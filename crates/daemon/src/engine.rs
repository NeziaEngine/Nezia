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
use crate::param::Params;
use crate::proto::v1::{ClipParams, GameParamValue, MixerDef};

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
        clip: Option<ClipParams>,
        reply: oneshot::Sender<Result<Option<SoundId>, String>>,
    },
    SetGameParams {
        values: Vec<GameParamValue>,
        reply: oneshot::Sender<Vec<String>>,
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

    /// Random Container を生成する。`None` = 子が無効 or 容量上限。`clip` の誤りは
    /// `EngineError::Invalid` で返る。
    pub async fn create_container(
        &self,
        children: Vec<BufferId>,
        clip: Option<ClipParams>,
    ) -> Result<Option<SoundId>, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::CreateContainer {
                children,
                clip,
                reply,
            })
            .map_err(|_| EngineError::Disconnected)?;
        rx.await
            .map_err(|_| EngineError::Disconnected)?
            .map_err(EngineError::Invalid)
    }

    /// ゲームパラメータの値を書く。まだ定義されていない名前を返す。
    pub async fn set_game_params(
        &self,
        values: Vec<GameParamValue>,
    ) -> Result<Vec<String>, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineRequest::SetGameParams { values, reply })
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
/// ゲーム向けの既定より大きくする。ゲームパラメータは、一度使うとエディタを閉じるまで登録が残るので
/// 多めにする (1 種類 46 B)。
fn authoring_config() -> EngineConfig {
    EngineConfig {
        max_buses: 64,
        max_reverbs: 16,
        max_compressors: 16,
        max_game_params: 1024,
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
    /// CreateContainer が登録した Random Container と、その子の Clip (と Custom Curve)。
    containers: HashMap<SoundId, (Vec<SoundId>, Option<AttenuationCurveId>)>,
    /// streaming としてロードした BufferId の集合。Play 時に先頭シークと
    /// ループフラグ設定 (worker 責務のため source looping と別系統) を行う。
    streaming_buffers: HashSet<BufferId>,
    params: Params,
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

/// 1 つの鳴り方で、バッファごとに Clip を登録する (入力と同じ順。無効なバッファは `None`)。
/// `clip` に誤りがあれば何も登録しない。
fn register_clips(
    engine: &mut SoundEngine,
    params: &mut Params,
    mixer: Option<&MixerState>,
    buffers: &[BufferId],
    looping: bool,
    bus: EntityId,
    clip: Option<&ClipParams>,
) -> Result<(Vec<Option<SoundId>>, Option<AttenuationCurveId>), String> {
    let Some(&first) = buffers.first() else {
        return Ok((Vec::new(), None));
    };
    let (mut p, curve) = clip_params(engine, first, looping, bus, clip);
    let mut param_curves = Vec::new();
    let chain = clip.map_or(Ok(()), |c| {
        mixer::clip_chain(c, mixer, &mut p)?;
        params.clip_links(engine, c, &mut p, &mut param_curves)
    });
    let sounds = chain.map(|()| {
        let mut all = vec![p; buffers.len()];
        for (p, &b) in all.iter_mut().zip(buffers) {
            p.buffer = b;
        }
        engine.register_clips(&all)
    });
    // Clip が使っている間は残る。
    for c in param_curves {
        let _ = engine.destroy_game_param_curve(c);
    }
    match sounds {
        Ok(sounds) => Ok((sounds, curve)),
        Err(msg) => {
            if let Some(c) = curve {
                let _ = engine.destroy_attenuation_curve(c);
            }
            Err(msg)
        }
    }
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
                    release_clips(engine, [sound], curve);
                }
            }
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => break, // Empty / Closed
        }
    }
}

fn release_clips(
    engine: &mut SoundEngine,
    sounds: impl IntoIterator<Item = SoundId>,
    curve: Option<AttenuationCurveId>,
) {
    for s in sounds {
        let _ = engine.unregister_sound(s);
    }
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
            let (sounds, curve) = match register_clips(
                engine,
                &mut res.params,
                mixer_state.as_ref(),
                &[buffer],
                looping,
                target_bus,
                clip.as_ref(),
            ) {
                Ok(r) => r,
                Err(msg) => {
                    let _ = reply.send(PlayReply::ClipInvalid(msg));
                    return;
                }
            };
            let Some(&Some(sound)) = sounds.first() else {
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
                None => release_clips(engine, [sound], curve),
            }
            let _ = reply.send(PlayReply::Source(handle));
        }
        EngineRequest::Stop { source, reply } => {
            let _ = reply.send(engine.stop_playing(source, 0.0));
        }
        EngineRequest::StopAll { reply } => {
            let _ = reply.send(engine.stop_all());
        }
        EngineRequest::CreateContainer {
            children,
            clip,
            reply,
        } => {
            // 子のバッファごとに Clip を登録し、それを子に持つ Random Container を作る。
            // ループと出力バスは、再生のたびに上書きする。
            let registered = register_clips(
                engine,
                &mut res.params,
                mixer_state.as_ref(),
                &children,
                false,
                master,
                clip.as_ref(),
            );
            let _ = reply.send(registered.map(|(sounds, curve)| {
                let clips: Vec<SoundId> = sounds.iter().flatten().copied().collect();
                let container = (clips.len() == sounds.len())
                    .then(|| engine.register_random(&clips))
                    .flatten();
                match container {
                    Some(id) => {
                        res.containers.insert(id, (clips, curve));
                    }
                    None => release_clips(engine, clips, curve),
                }
                container
            }));
        }
        EngineRequest::SetGameParams { values, reply } => {
            let undefined = values
                .into_iter()
                .filter(|v| !res.params.set(engine, &v.name, v.value))
                .map(|v| v.name)
                .collect();
            let _ = reply.send(undefined);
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
                Some((children, curve)) => {
                    let ok = engine.unregister_sound(container);
                    release_clips(engine, children, curve);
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
            let result = match mixer::build_mixer(engine, &mut res.params, &def) {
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

#[cfg(test)]
mod tests {
    //! 出力を録って確かめる。オーディオデバイスが無ければ飛ばす。

    use super::*;
    use crate::proto::v1::{
        BusDef, EffectDef, EffectParamLink, GameParamDef, GameParamLink, GameParamTarget,
        LowPassParams, effect_def,
    };

    struct Rig {
        engine: SoundEngine,
        master: EntityId,
        mixer: Option<MixerState>,
        res: Resources,
        capture: nezia_core::CaptureReader,
        buffer: BufferId,
    }

    impl Rig {
        fn new() -> Option<Self> {
            let Ok(mut engine) = SoundEngine::with_config(authoring_config()) else {
                eprintln!("no audio device available; skipping");
                return None;
            };
            let capture = engine.enable_master_capture().unwrap();
            // 振幅 0.1 の 1 kHz。
            let rate = capture.sample_rate();
            let sine: Vec<f32> = (0..rate)
                .map(|i| (i as f32 * 1000.0 * std::f32::consts::TAU / rate as f32).sin() * 0.1)
                .collect();
            let buffer = engine.load_from_pcm(&sine, 1, rate);
            Some(Self {
                master: engine.master_bus(),
                engine,
                mixer: None,
                res: Resources::default(),
                capture,
                buffer,
            })
        }

        fn request<T>(&mut self, req: impl FnOnce(oneshot::Sender<T>) -> EngineRequest) -> T {
            let (reply, mut rx) = oneshot::channel();
            handle(
                &mut self.engine,
                self.master,
                &mut self.mixer,
                &mut self.res,
                req(reply),
            );
            rx.try_recv().unwrap()
        }

        fn play(&mut self, bus: Option<&str>, clip: Option<ClipParams>) -> PlayReply {
            let (buffer, bus) = (self.buffer, bus.map(Into::into));
            self.request(|reply| EngineRequest::Play {
                buffer,
                volume: 1.0,
                pitch: 1.0,
                looping: true,
                bus,
                clip,
                reply,
            })
        }

        fn set(&mut self, name: &str, value: f32) -> Vec<String> {
            let values = vec![GameParamValue {
                name: name.into(),
                value,
            }];
            self.request(|reply| EngineRequest::SetGameParams { values, reply })
        }

        fn load(&mut self, buses: Vec<BusDef>) -> Result<(), String> {
            let def = MixerDef {
                buses,
                sends: vec![],
            };
            self.request(|reply| EngineRequest::LoadMixer { def, reply })
                .map(|_| ())
        }

        fn stop(&mut self) {
            assert!(self.request(|reply| EngineRequest::StopAll { reply }));
        }

        /// 変更が出力に届くのを待ってから、0.1 秒のピークを測る。
        fn peak(&mut self) -> f32 {
            let mut data = vec![0.0; 1 << 16];
            let mut last = 0.0;
            for ms in [250, 100] {
                for _ in 0..ms / 10 {
                    self.engine.poll_notifications(|_| {});
                    std::thread::sleep(Duration::from_millis(10));
                }
                let n = self.capture.read_interleaved(&mut data);
                last = data[..n].iter().fold(0.0f32, |m, v| m.max(v.abs()));
            }
            last
        }

        #[track_caller]
        fn expect(&mut self, want: f32) {
            let got = self.peak();
            assert!((got - want).abs() < want * 0.1, "{got} != {want}");
        }
    }

    fn def(name: &str, max: f32) -> Option<GameParamDef> {
        Some(GameParamDef {
            name: name.into(),
            max,
            ..Default::default()
        })
    }

    /// 0 で -20 dB、`max` で 0 dB。
    fn fade(name: &str, max: f32) -> GameParamLink {
        GameParamLink {
            param: def(name, max),
            target: GameParamTarget::Volume as i32,
            curve: vec![-20.0, 0.0],
        }
    }

    fn clip(params: Vec<GameParamLink>) -> Option<ClipParams> {
        Some(ClipParams {
            params,
            ..Default::default()
        })
    }

    #[test]
    fn clip_and_container_follow_the_value() {
        let Some(mut r) = Rig::new() else { return };
        assert_eq!(r.set("rpm", 50.0), ["rpm"], "まだ定義されていない");
        assert!(matches!(
            r.play(None, clip(vec![fade("RPM", 100.0)])),
            PlayReply::Source(Some(_))
        ));
        let half = r.peak(); // 先に書いた値 (50) から鳴り始める
        assert!(half > 0.01);
        assert!(r.set("Rpm", 0.0).is_empty(), "大文字小文字は区別しない");
        r.expect(half * 0.316);
        assert!(r.set("rpm", 100.0).is_empty());
        r.expect(half / 0.316);

        // 範囲を変えても、書いた値は残る。
        r.stop();
        let _ = r.play(None, clip(vec![fade("rpm", 200.0)]));
        r.expect(half);

        r.stop();
        let (children, bus) = (vec![r.buffer; 2], None);
        let container = r
            .request(|reply| EngineRequest::CreateContainer {
                children,
                clip: clip(vec![fade("rpm", 200.0)]),
                reply,
            })
            .unwrap()
            .unwrap();
        let _ = r.request(|reply| EngineRequest::PlayContainer {
            container,
            volume: 1.0,
            pitch: 1.0,
            looping: true,
            bus,
            reply,
        });
        r.expect(half);
        assert!(r.set("rpm", 200.0).is_empty());
        r.expect(half / 0.316);
        assert!(r.request(|reply| EngineRequest::DestroyContainer { container, reply }));
    }

    #[test]
    fn mixer_follows_the_value() {
        let Some(mut r) = Rig::new() else { return };
        let bus = |gain_link, cutoff: Vec<f32>| BusDef {
            name: "BGM".into(),
            gain: 1.0,
            params: vec![gain_link],
            effects: vec![EffectDef {
                enabled: true,
                params: Some(effect_def::Params::LowPass(LowPassParams {
                    cutoff: 20_000.0,
                    q: 0.7,
                })),
                links: vec![EffectParamLink {
                    param: def("muffle", 1.0),
                    effect_param: 0,
                    curve: cutoff,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        // 何度ロードし直しても、つなぎ (全体で 64 件まで) がたまらない。
        for _ in 0..70 {
            r.load(vec![bus(fade("danger", 1.0), vec![20_000.0, 20.0])])
                .unwrap();
        }
        let _ = r.play(Some("BGM"), None);
        let low = r.peak();
        assert!(low > 0.001);
        assert!(r.set("danger", 1.0).is_empty());
        r.expect(low * 10.0);
        assert!(r.set("muffle", 1.0).is_empty());
        assert!(r.peak() < low);

        let mut pitch = fade("danger", 1.0);
        pitch.target = GameParamTarget::Pitch as i32;
        let mut twice = bus(fade("danger", 1.0), vec![0.0]);
        let link = twice.effects[0].links[0].clone();
        twice.effects[0].links.push(link);
        for bad in [
            bus(pitch, vec![0.0]),
            bus(fade("danger", 1.0), vec![]),
            twice,
        ] {
            assert!(r.load(vec![bad]).is_err());
        }
    }

    #[test]
    fn invalid_clip_params_are_rejected() {
        let Some(mut r) = Rig::new() else { return };
        let mut no_def = fade("a", 1.0);
        no_def.param = None;
        let mut no_curve = fade("a", 1.0);
        no_curve.curve.clear();
        let mut bad_target = fade("a", 1.0);
        bad_target.target = 9;
        for bad in [
            vec![no_def],
            vec![no_curve],
            vec![bad_target],
            vec![fade("", 1.0)],
            vec![fade("a", 0.0)],
            vec![fade("a", 1.0); 5],
        ] {
            assert!(matches!(r.play(None, clip(bad)), PlayReply::ClipInvalid(_)));
        }
    }
}
