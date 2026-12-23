//! `PreviewDaemon` gRPC service の実装。
//!
//! 各 RPC を `EngineHandle` への要求に変換し、エンジンスレッドからの応答を待って
//! gRPC レスポンスに詰め替える。失敗は `tonic::Status` にマップする。

use std::pin::Pin;

use tokio::sync::broadcast;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use crate::engine::{EngineError, EngineHandle, PlayReply};
use crate::proto::v1::engine_event;
use crate::proto::v1::preview_daemon_server::PreviewDaemon;
use crate::proto::v1::{
    BufferId as ProtoBufferId, BusHandle as ProtoBusHandle, CaptureOverflowEvent,
    ComputePeaksRequest, ComputePeaksResponse, ContainerHandle as ProtoContainerHandle,
    CreateContainerRequest, CreateContainerResponse, DestroyContainerRequest,
    DestroyContainerResponse, EngineEvent, LoadBufferRequest, LoadBufferResponse, LoadMixerRequest,
    LoadMixerResponse, NamedBus, PingRequest, PingResponse, PlayContainerRequest, PlayFailedEvent,
    PlayRequest, PlayResponse, SourceHandle as ProtoSourceHandle, SourceStoppedEvent,
    StopAllRequest, StopAllResponse, StopRequest, StopResponse, StreamingUnderrunEvent,
    SubscribeEventsRequest, SubscriberLaggedEvent,
};

pub struct PreviewService {
    engine: EngineHandle,
    version: String,
}

impl PreviewService {
    pub fn new(engine: EngineHandle, version: impl Into<String>) -> Self {
        Self {
            engine,
            version: version.into(),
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

/// proto の `SourceHandle` は 0.3.x から Playing ID を運ぶ (proto の改名は 9d-3)。
fn to_proto_source(id: nezia_core::PlayingId) -> ProtoSourceHandle {
    ProtoSourceHandle {
        index: id.index,
        generation: id.generation,
    }
}

fn from_proto_source(handle: &ProtoSourceHandle) -> nezia_core::PlayingId {
    nezia_core::PlayingId {
        index: handle.index,
        generation: handle.generation,
    }
}

/// core の通知を proto へ変換する。
///
/// `VoiceEnded` は理由が `Failed` なら `PlayFailed`、それ以外は `SourceStopped` に写す
/// (proto の名前は 0.3.x 後半で `SubscribeNotifications` 系に改名予定)。
fn to_proto_event(n: nezia_core::Notification) -> Option<engine_event::Event> {
    use nezia_core::{EndReason, Notification};
    match n {
        Notification::VoiceEnded {
            reason: EndReason::Failed,
            ..
        } => Some(engine_event::Event::PlayFailed(PlayFailedEvent {})),
        Notification::VoiceEnded { playing, .. } => {
            Some(engine_event::Event::SourceStopped(SourceStoppedEvent {
                source: Some(to_proto_source(playing)),
            }))
        }
        Notification::StreamingUnderrun { buffer } => Some(engine_event::Event::StreamingUnderrun(
            StreamingUnderrunEvent {
                buffer: Some(to_proto_buffer(buffer)),
            },
        )),
        Notification::CaptureOverflow { dropped_samples } => {
            Some(engine_event::Event::CaptureOverflow(CaptureOverflowEvent {
                dropped_samples,
            }))
        } // daemon はまだ Event を呼ばない (9d-3 で proto に載せる)。
        // Event 系の通知の配信は proto の改名 (項目 10-3) で行う。
        Notification::EventEnded { .. }
        | Notification::UserNotify { .. }
        | Notification::EventFailed { .. }
        | Notification::EventStarted { .. }
        | Notification::PlayFailed { .. }
        | Notification::ContainerPicked { .. }
        | Notification::SnapshotFadeCompleted { .. }
        | Notification::DeviceLost
        | Notification::VoiceStarted { .. }
        | Notification::VoiceVirtualized { .. }
        | Notification::VoiceRestored { .. }
        | Notification::LoopWrapped { .. } => None,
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
        match self
            .engine
            .load(req.path, req.streaming, req.buffer_seconds)
            .await
        {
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
                source: Some(to_proto_source(id)),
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
        let source = request
            .into_inner()
            .source
            .as_ref()
            .map(from_proto_source)
            .ok_or_else(|| Status::invalid_argument("source is required"))?;
        let accepted = self.engine.stop(source).await.map_err(map_engine_error)?;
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
            let buffer = nezia_core::load_from_memory(&bytes)
                .map_err(|e| Status::internal(format!("decode failed: {e}")))?;
            let samples = buffer
                .samples()
                .ok_or_else(|| Status::internal("decoded buffer is not static"))?;
            Ok(compute_peak_bins(
                samples,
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
            .create_container(children)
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
                source: Some(to_proto_source(id)),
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

    type SubscribeEventsStream = Pin<Box<dyn Stream<Item = Result<EngineEvent, Status>> + Send>>;

    async fn subscribe_events(
        &self,
        _request: Request<SubscribeEventsRequest>,
    ) -> Result<Response<Self::SubscribeEventsStream>, Status> {
        let mut rx = self.engine.subscribe_events();
        // broadcast → gRPC ストリームへの中継タスク。クライアント切断で
        // mpsc の send が失敗し、タスクは自然に終了する。
        let (tx, out) = tokio::sync::mpsc::channel::<Result<EngineEvent, Status>>(64);
        tokio::spawn(async move {
            loop {
                let item = match rx.recv().await {
                    Ok(ev) => match to_proto_event(ev) {
                        Some(event) => EngineEvent { event: Some(event) },
                        None => continue,
                    },
                    // 購読者が配信に追いつけなかった: 取りこぼし数を通知して継続。
                    Err(broadcast::error::RecvError::Lagged(n)) => EngineEvent {
                        event: Some(engine_event::Event::SubscriberLagged(
                            SubscriberLaggedEvent { events_dropped: n },
                        )),
                    },
                    // エンジンスレッド終了 → ストリームを閉じる。
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if tx.send(Ok(item)).await.is_err() {
                    break; // クライアント切断。
                }
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(out),
        )))
    }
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
