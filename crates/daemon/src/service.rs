//! `PreviewDaemon` gRPC service の実装。
//!
//! 各 RPC を `EngineHandle` への要求に変換し、エンジンスレッドからの応答を待って
//! gRPC レスポンスに詰め替える。失敗は `tonic::Status` にマップする。

use std::pin::Pin;

use nezia_core::{AdpcmLayer, BufferStorage, LoadOptions, Notification};
use tokio::sync::{broadcast, watch};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::engine::{EngineError, EngineHandle, PlayReply};
use crate::proto::v1 as pb;
use crate::proto::v1::notification::Kind;
use crate::proto::v1::preview_daemon_server::PreviewDaemon;
use crate::proto::v1::{
    AdpcmLayer as ProtoLayer, BufferId as ProtoBufferId, BufferStorage as ProtoStorage,
    BusHandle as ProtoBusHandle, ComputePeaksRequest, ComputePeaksResponse,
    ContainerHandle as ProtoContainerHandle, CreateContainerRequest, CreateContainerResponse,
    DestroyContainerRequest, DestroyContainerResponse, LoadBufferRequest, LoadBufferResponse,
    LoadMixerRequest, LoadMixerResponse, NamedBus, PingRequest, PingResponse, PlayContainerRequest,
    PlayRequest, PlayResponse, PlayingHandle, SetGameParamsRequest, SetGameParamsResponse,
    StopAllRequest, StopAllResponse, StopRequest, StopResponse, SubscribeNotificationsRequest,
};

pub struct PreviewService {
    engine: EngineHandle,
    version: String,
    /// 終了を始めたら `true`。開いたままの配信を閉じる。
    closing: watch::Receiver<bool>,
}

impl PreviewService {
    pub fn new(
        engine: EngineHandle,
        version: impl Into<String>,
        closing: watch::Receiver<bool>,
    ) -> Self {
        Self {
            engine,
            version: version.into(),
            closing,
        }
    }
}

/// `EngineError` を gRPC Status にマップする。
fn map_engine_error(err: EngineError) -> Status {
    match err {
        EngineError::Disconnected => Status::unavailable("engine thread is no longer running"),
        EngineError::Load(msg) => Status::internal(msg),
        EngineError::Invalid(msg) => Status::invalid_argument(msg),
    }
}

fn to_proto_buffer(id: nezia_core::BufferId) -> ProtoBufferId {
    ProtoBufferId {
        index: id.index,
        generation: id.generation,
    }
}

fn from_proto_buffer(id: &ProtoBufferId) -> nezia_core::BufferId {
    nezia_core::BufferId {
        index: id.index,
        generation: id.generation,
    }
}

fn to_proto_playing(id: nezia_core::PlayingId) -> PlayingHandle {
    PlayingHandle {
        index: id.index,
        generation: id.generation,
    }
}

fn from_proto_playing(handle: &PlayingHandle) -> nezia_core::PlayingId {
    nezia_core::PlayingId {
        index: handle.index,
        generation: handle.generation,
    }
}

/// proto の `NotificationKind` の値 (core の値 + 1) を core の種類にする。
fn from_proto_kind(v: i32) -> Option<nezia_core::NotificationKind> {
    u8::try_from(v.checked_sub(1)?)
        .ok()
        .and_then(nezia_core::NotificationKind::from_u8)
        .filter(|&k| !is_load_result(k))
}

/// 非同期ロードの結果か。daemon は `load_async` を使わないので届かず、proto にも無い。
fn is_load_result(k: nezia_core::NotificationKind) -> bool {
    use nezia_core::NotificationKind as K;
    matches!(k, K::BufferLoaded | K::LoadFailed)
}

/// 購読者が受け取る種類のビット (core の `NotificationKind` の値)。空なら既定の種類。
/// 未知の種類 (未指定の 0 を含む) があれば、その値を `Err` で返す。
fn subscription_mask(kinds: &[i32]) -> Result<u32, i32> {
    if kinds.is_empty() {
        return Ok(nezia_core::NotificationKind::ALL
            .iter()
            .filter(|&&k| k.is_default_enabled() && !is_load_result(k))
            .fold(0, |m, k| m | 1 << *k as u8));
    }
    kinds.iter().try_fold(0u32, |m, &v| {
        from_proto_kind(v).map(|k| m | 1 << k as u8).ok_or(v)
    })
}

/// core の通知を proto へ変換する (1:1)。proto に無い種類は `None`。
fn to_proto_notification(n: nezia_core::Notification) -> Option<Kind> {
    use nezia_core::{EndReason, EventFailReason, Notification as N, PlayFailReason};
    let playing = |p| Some(to_proto_playing(p));
    Some(match n {
        N::BufferLoaded { .. } | N::LoadFailed { .. } => return None,
        N::VoiceEnded { playing: p, reason } => Kind::VoiceEnded(pb::VoiceEnded {
            playing: playing(p),
            reason: match reason {
                EndReason::Finished => pb::EndReason::Finished,
                EndReason::Stopped => pb::EndReason::Stopped,
                EndReason::StopAll => pb::EndReason::StopAll,
                EndReason::Failed => pb::EndReason::Failed,
            } as i32,
        }),
        N::StreamingUnderrun { buffer } => Kind::StreamingUnderrun(pb::StreamingUnderrun {
            buffer: Some(to_proto_buffer(buffer)),
        }),
        N::CaptureOverflow { dropped_samples } => {
            Kind::CaptureOverflow(pb::CaptureOverflow { dropped_samples })
        }
        N::EventEnded { playing: p } => Kind::EventEnded(pb::EventEnded {
            playing: playing(p),
        }),
        N::UserNotify { playing: p, tag } => Kind::UserNotify(pb::UserNotify {
            playing: playing(p),
            tag,
        }),
        N::EventFailed { playing: p, reason } => Kind::EventFailed(pb::EventFailed {
            playing: playing(p),
            reason: match reason {
                EventFailReason::TimedActionOverflow => pb::EventFailReason::TimedActionOverflow,
                EventFailReason::UnknownId => pb::EventFailReason::UnknownId,
            } as i32,
        }),
        N::EventStarted { playing: p } => Kind::EventStarted(pb::EventStarted {
            playing: playing(p),
        }),
        N::PlayFailed { playing: p, reason } => Kind::PlayFailed(pb::PlayFailed {
            playing: playing(p),
            reason: match reason {
                PlayFailReason::SoundUnavailable => pb::PlayFailReason::SoundUnavailable,
                PlayFailReason::BufferUnloaded => pb::PlayFailReason::BufferUnloaded,
                PlayFailReason::VoiceLimit => pb::PlayFailReason::VoiceLimit,
            } as i32,
        }),
        N::ContainerPicked { playing: p, index } => Kind::ContainerPicked(pb::ContainerPicked {
            playing: playing(p),
            index,
        }),
        N::SnapshotFadeCompleted { snapshot } => {
            Kind::SnapshotFadeCompleted(pb::SnapshotFadeCompleted {
                snapshot: Some(pb::SnapshotHandle {
                    index: snapshot.index,
                    generation: snapshot.generation,
                }),
            })
        }
        N::DeviceLost => Kind::DeviceLost(pb::DeviceLost {}),
        N::VoiceStarted { playing: p } => Kind::VoiceStarted(pb::VoiceStarted {
            playing: playing(p),
        }),
        N::VoiceVirtualized { playing: p } => Kind::VoiceVirtualized(pb::VoiceVirtualized {
            playing: playing(p),
        }),
        N::VoiceRestored { playing: p } => Kind::VoiceRestored(pb::VoiceRestored {
            playing: playing(p),
        }),
        N::LoopWrapped { playing: p, count } => Kind::LoopWrapped(pb::LoopWrapped {
            playing: playing(p),
            count,
        }),
        N::FilteredVoiceOverflow { count } => {
            Kind::FilteredVoiceOverflow(pb::FilteredVoiceOverflow { count })
        }
        N::ParamVoiceOverflow { count } => {
            Kind::ParamVoiceOverflow(pb::ParamVoiceOverflow { count })
        }
    })
}

/// 省略した項目はエンジンの既定にする。
fn load_options(storage: ProtoStorage, max_layer: ProtoLayer) -> LoadOptions {
    let default = LoadOptions::default();
    LoadOptions {
        storage: match storage {
            ProtoStorage::Unspecified => default.storage,
            ProtoStorage::Adpcm => BufferStorage::Adpcm,
            ProtoStorage::Pcm16 => BufferStorage::Pcm16,
        },
        max_layer: match max_layer {
            ProtoLayer::Unspecified => default.max_layer,
            ProtoLayer::Base => AdpcmLayer::Base,
            ProtoLayer::Mid => AdpcmLayer::Mid,
            ProtoLayer::High => AdpcmLayer::High,
        },
    }
}

#[tonic::async_trait]
impl PreviewDaemon for PreviewService {
    async fn load_buffer(
        &self,
        request: Request<LoadBufferRequest>,
    ) -> Result<Response<LoadBufferResponse>, Status> {
        let req = request.into_inner();
        if req.path.is_empty() {
            return Err(Status::invalid_argument("path must not be empty"));
        }
        let options = load_options(req.storage(), req.max_layer());
        let result = if req.streaming {
            self.engine
                .load_streaming(req.path, req.buffer_seconds)
                .await
        } else {
            self.engine.load(req.path, options).await
        };
        match result {
            Ok(id) => Ok(Response::new(LoadBufferResponse {
                buffer: Some(to_proto_buffer(id)),
            })),
            Err(EngineError::Load(msg)) => Err(Status::internal(msg)),
            Err(err) => Err(map_engine_error(err)),
        }
    }

    async fn play(&self, request: Request<PlayRequest>) -> Result<Response<PlayResponse>, Status> {
        let req = request.into_inner();
        let buffer = req
            .buffer
            .as_ref()
            .map(from_proto_buffer)
            .ok_or_else(|| Status::invalid_argument("buffer is required"))?;
        let bus = (!req.bus.is_empty()).then(|| req.bus.clone());

        match self
            .engine
            .play(buffer, req.volume, req.pitch, req.looping, bus, req.clip)
            .await
            .map_err(map_engine_error)?
        {
            PlayReply::Source(Some(id)) => Ok(Response::new(PlayResponse {
                playing: Some(to_proto_playing(id)),
            })),
            PlayReply::Source(None) => Err(Status::resource_exhausted(
                "could not spawn source (invalid buffer or voice capacity reached)",
            )),
            PlayReply::UnknownBus => Err(Status::not_found(format!(
                "bus {:?} not found (load a mixer first)",
                req.bus
            ))),
            PlayReply::ClipInvalid(msg) => Err(Status::invalid_argument(msg)),
        }
    }

    async fn load_mixer(
        &self,
        request: Request<LoadMixerRequest>,
    ) -> Result<Response<LoadMixerResponse>, Status> {
        let def = request
            .into_inner()
            .mixer
            .ok_or_else(|| Status::invalid_argument("mixer is required"))?;
        let buses = self
            .engine
            .load_mixer(def)
            .await
            .map_err(map_engine_error)?;
        Ok(Response::new(LoadMixerResponse {
            buses: buses
                .into_iter()
                .map(|(name, id)| NamedBus {
                    name,
                    bus: Some(ProtoBusHandle {
                        index: id.index,
                        generation: id.generation,
                    }),
                })
                .collect(),
        }))
    }

    async fn stop(&self, request: Request<StopRequest>) -> Result<Response<StopResponse>, Status> {
        let playing = request
            .into_inner()
            .playing
            .as_ref()
            .map(from_proto_playing)
            .ok_or_else(|| Status::invalid_argument("playing is required"))?;
        let accepted = self.engine.stop(playing).await.map_err(map_engine_error)?;
        Ok(Response::new(StopResponse { accepted }))
    }

    async fn stop_all(
        &self,
        _request: Request<StopAllRequest>,
    ) -> Result<Response<StopAllResponse>, Status> {
        let accepted = self.engine.stop_all().await.map_err(map_engine_error)?;
        Ok(Response::new(StopAllResponse { accepted }))
    }

    async fn compute_peaks(
        &self,
        request: Request<ComputePeaksRequest>,
    ) -> Result<Response<ComputePeaksResponse>, Status> {
        let req = request.into_inner();
        if req.path.is_empty() {
            return Err(Status::invalid_argument("path must not be empty"));
        }
        if req.bins == 0 || req.bins > 4096 {
            return Err(Status::invalid_argument("bins must be in 1..=4096"));
        }
        let bins = req.bins as usize;
        let path = req.path;
        // エンジン (再生系) には触れない: デコードとビン分割はブロッキング
        // タスクで完結させ、tokio ワーカーを塞がない。
        let peaks = tokio::task::spawn_blocking(move || -> Result<Vec<f32>, Status> {
            let bytes = std::fs::read(&path)
                .map_err(|e| Status::not_found(format!("read {path:?}: {e}")))?;
            let options = LoadOptions {
                storage: BufferStorage::Pcm16,
                ..LoadOptions::default()
            };
            let buffer = nezia_core::load_from_memory_with(&bytes, options)
                .map_err(|e| Status::internal(format!("decode failed: {e}")))?;
            let samples = buffer
                .to_pcm()
                .ok_or_else(|| Status::internal("decoded buffer is not static"))?;
            Ok(compute_peak_bins(
                &samples,
                buffer.channels.max(1) as usize,
                bins,
            ))
        })
        .await
        .map_err(|e| Status::internal(format!("peaks task panicked: {e}")))??;

        Ok(Response::new(ComputePeaksResponse { peaks }))
    }

    async fn ping(&self, _request: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        Ok(Response::new(PingResponse {
            version: self.version.clone(),
        }))
    }

    async fn create_container(
        &self,
        request: Request<CreateContainerRequest>,
    ) -> Result<Response<CreateContainerResponse>, Status> {
        let req = request.into_inner();
        if req.children.is_empty() {
            return Err(Status::invalid_argument("children must not be empty"));
        }
        let children: Vec<nezia_core::BufferId> =
            req.children.iter().map(from_proto_buffer).collect();
        match self
            .engine
            .create_container(children, req.clip)
            .await
            .map_err(map_engine_error)?
        {
            Some(id) => Ok(Response::new(CreateContainerResponse {
                container: Some(ProtoContainerHandle {
                    index: id.index,
                    generation: id.generation,
                }),
            })),
            None => Err(Status::resource_exhausted(
                "could not create container (invalid child buffer or capacity reached)",
            )),
        }
    }

    async fn play_container(
        &self,
        request: Request<PlayContainerRequest>,
    ) -> Result<Response<PlayResponse>, Status> {
        let req = request.into_inner();
        let container = req
            .container
            .as_ref()
            .map(|c| nezia_core::SoundId {
                index: c.index,
                generation: c.generation,
            })
            .ok_or_else(|| Status::invalid_argument("container is required"))?;
        let bus = (!req.bus.is_empty()).then(|| req.bus.clone());
        match self
            .engine
            .play_container(container, req.volume, req.pitch, req.looping, bus)
            .await
            .map_err(map_engine_error)?
        {
            PlayReply::Source(Some(id)) => Ok(Response::new(PlayResponse {
                playing: Some(to_proto_playing(id)),
            })),
            PlayReply::Source(None) => Err(Status::resource_exhausted(
                "could not play container (stale handle, invalid child, or voice capacity)",
            )),
            PlayReply::UnknownBus => Err(Status::not_found(format!(
                "bus {:?} not found (load a mixer first)",
                req.bus
            ))),
            PlayReply::ClipInvalid(msg) => Err(Status::invalid_argument(msg)),
        }
    }

    async fn destroy_container(
        &self,
        request: Request<DestroyContainerRequest>,
    ) -> Result<Response<DestroyContainerResponse>, Status> {
        let container = request
            .into_inner()
            .container
            .as_ref()
            .map(|c| nezia_core::SoundId {
                index: c.index,
                generation: c.generation,
            })
            .ok_or_else(|| Status::invalid_argument("container is required"))?;
        let destroyed = self
            .engine
            .destroy_container(container)
            .await
            .map_err(map_engine_error)?;
        Ok(Response::new(DestroyContainerResponse { destroyed }))
    }

    async fn set_game_params(
        &self,
        request: Request<SetGameParamsRequest>,
    ) -> Result<Response<SetGameParamsResponse>, Status> {
        let values = request.into_inner().values;
        if values.iter().any(|v| v.name.is_empty() || v.value.is_nan()) {
            return Err(Status::invalid_argument(
                "each value needs a name and a number",
            ));
        }
        let undefined = self
            .engine
            .set_game_params(values)
            .await
            .map_err(map_engine_error)?;
        Ok(Response::new(SetGameParamsResponse { undefined }))
    }

    async fn list_macros(
        &self,
        _request: Request<pb::ListMacrosRequest>,
    ) -> Result<Response<pb::ListMacrosResponse>, Status> {
        Ok(Response::new(crate::macros::list()))
    }

    async fn resolve_macro(
        &self,
        request: Request<pb::ResolveMacroRequest>,
    ) -> Result<Response<pb::ResolveMacroResponse>, Status> {
        crate::macros::resolve(&request.into_inner())
            .map(Response::new)
            .map_err(Status::invalid_argument)
    }

    type SubscribeNotificationsStream =
        Pin<Box<dyn Stream<Item = Result<pb::Notification, Status>> + Send>>;

    async fn subscribe_notifications(
        &self,
        request: Request<SubscribeNotificationsRequest>,
    ) -> Result<Response<Self::SubscribeNotificationsStream>, Status> {
        let mask = subscription_mask(&request.into_inner().kinds)
            .map_err(|v| Status::invalid_argument(format!("unknown notification kind {v}")))?;
        let rx = self.engine.subscribe_notifications();
        Ok(Response::new(Box::pin(relay_notifications(
            rx,
            mask,
            self.closing.clone(),
        ))))
    }
}

/// broadcast → gRPC ストリームへの中継。クライアントの切断か、daemon の終了
/// (`closing` が `true`) で終わる。
///
/// 終了時に閉じないと、購読が開いている限り graceful shutdown が終わらない。
fn relay_notifications(
    mut rx: broadcast::Receiver<Notification>,
    mask: u32,
    mut closing: watch::Receiver<bool>,
) -> ReceiverStream<Result<pb::Notification, Status>> {
    let (tx, out) = tokio::sync::mpsc::channel(64);
    let relay = async move {
        loop {
            let kind = match rx.recv().await {
                Ok(n) if mask & (1 << n.kind() as u8) == 0 => continue,
                Ok(n) => match to_proto_notification(n) {
                    Some(kind) => kind,
                    None => continue,
                },
                // 購読者が配信に追いつけなかった: 取りこぼし数を通知して継続。
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    Kind::SubscriberLagged(pb::SubscriberLagged {
                        notifications_dropped: n,
                    })
                }
                // エンジンスレッド終了 → ストリームを閉じる。
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let item = pb::Notification { kind: Some(kind) };
            if tx.send(Ok(item)).await.is_err() {
                break; // クライアント切断。
            }
        }
    };
    tokio::spawn(async move {
        tokio::select! {
            () = relay => {}
            _ = closing.wait_for(|c| *c) => {}
        }
    });
    ReceiverStream::new(out)
}

/// interleaved PCM を `bins` 個の等幅ビンへ分割し、各ビンの max |sample|
/// (全チャンネル混合、[0, 1] クランプ) を返す。戻り値の長さは常に `bins`
/// (フレーム数がビン数より少ない場合、余りのビンは 0.0)。
///
/// 波形表示という Editor 固有の加工なので core ではなく daemon (ツール層) に置く。
fn compute_peak_bins(samples: &[i16], channels: usize, bins: usize) -> Vec<f32> {
    let mut peaks = vec![0.0f32; bins];
    let frames = samples.len() / channels;
    if frames == 0 {
        return peaks;
    }
    for frame in 0..frames {
        let bin = (frame * bins) / frames;
        let base = frame * channels;
        for ch in 0..channels {
            let v = (samples[base + ch] as f32 * nezia_core::I16_TO_F32).abs();
            if v > peaks[bin] {
                peaks[bin] = v;
            }
        }
    }
    for p in &mut peaks {
        *p = p.min(1.0);
    }
    peaks
}

#[cfg(test)]
mod tests {
    use super::*;
    use nezia_core::{EndReason, Notification as N, NotificationKind, PlayingId};

    const P: PlayingId = PlayingId {
        index: 3,
        generation: 7,
    };

    #[tokio::test]
    async fn closing_ends_an_open_subscription() {
        use tokio_stream::StreamExt;

        let (events, rx) = broadcast::channel(256);
        let (closing_tx, closing) = watch::channel(false);
        let mut out = relay_notifications(rx, u32::MAX, closing);
        events.send(N::EventEnded { playing: P }).unwrap();
        assert!(out.next().await.unwrap().is_ok());

        // 受け取り手が読まず、中継が送信待ちで止まっていても閉じる。
        for _ in 0..200 {
            events.send(N::EventEnded { playing: P }).unwrap();
        }
        tokio::task::yield_now().await;
        closing_tx.send(true).unwrap();
        let rest = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while out.next().await.is_some() {}
        });
        assert!(rest.await.is_ok(), "ストリームが閉じない");
    }

    #[test]
    fn proto_kinds_are_core_kinds_plus_one() {
        assert_eq!(
            from_proto_kind(pb::NotificationKind::Unspecified as i32),
            None
        );
        assert_eq!(
            from_proto_kind(pb::NotificationKind::VoiceEnded as i32),
            Some(NotificationKind::VoiceEnded)
        );
        assert_eq!(
            from_proto_kind(pb::NotificationKind::FilteredVoiceOverflow as i32),
            Some(NotificationKind::FilteredVoiceOverflow)
        );
        for k in NotificationKind::ALL {
            let want = (!is_load_result(k)).then_some(k);
            assert_eq!(from_proto_kind(k as i32 + 1), want);
        }
        assert_eq!(
            from_proto_kind(NotificationKind::ALL.len() as i32 + 1),
            None
        );
    }

    #[test]
    fn empty_subscription_means_the_default_kinds() {
        let m = subscription_mask(&[]).unwrap();
        assert_ne!(m & 1 << NotificationKind::EventEnded as u8, 0);
        assert_eq!(m & 1 << NotificationKind::LoopWrapped as u8, 0);

        let m = subscription_mask(&[pb::NotificationKind::LoopWrapped as i32]).unwrap();
        assert_eq!(m, 1 << NotificationKind::LoopWrapped as u8);
        assert!(subscription_mask(&[999]).is_err());
        assert!(subscription_mask(&[0]).is_err(), "未指定は拒否する");
    }

    #[test]
    fn notifications_map_one_to_one() {
        let n = to_proto_notification(N::VoiceEnded {
            playing: P,
            reason: EndReason::StopAll,
        });
        let Some(Kind::VoiceEnded(v)) = n else {
            panic!("{n:?}")
        };
        assert_eq!(v.playing, Some(to_proto_playing(P)));
        assert_eq!(v.reason, pb::EndReason::StopAll as i32);

        let n = to_proto_notification(N::LoopWrapped {
            playing: P,
            count: 5,
        });
        assert!(matches!(
            n,
            Some(Kind::LoopWrapped(pb::LoopWrapped { count: 5, .. }))
        ));
        assert!(matches!(
            to_proto_notification(N::DeviceLost),
            Some(Kind::DeviceLost(_))
        ));
    }
}
