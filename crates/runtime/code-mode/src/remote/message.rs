use std::{
    fmt::Display,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nanocode_sync::{OnceCell, Slot};
use nanocode_sync::{Sink, SinkExt, Stream, StreamExt};
use nanocode_sync::{mpsc, oneshot};

#[cfg(not(target_family = "wasm"))]
use super::wire::WireDecoder;
use super::wire::{WIRE_CHUNK_BYTES_MAX, WireEncoder};
use super::{PEER_CLOSED, RemoteDelivery, RemoteFrame, RemoteLink};
use crate::embedded::{CodeModeHostError, HostFuture};

const STREAM_LOST: &str = "the message stream was lost when its reader could not start";
const READER_STOPPED: &str = "the message stream's reader stopped";

type Received = Result<String, String>;

enum Queued<M> {
    Frames(Vec<String>),
    Raw(Vec<M>),
}

type Writes<M> = mpsc::UnboundedSender<(Queued<M>, Option<oneshot::Sender<bool>>)>;

pub struct MessageWriter<M> {
    writes: Writes<M>,
    failed: Arc<AtomicBool>,
}

impl<M> Clone for MessageWriter<M> {
    fn clone(&self) -> Self {
        Self {
            writes: self.writes.clone(),
            failed: Arc::clone(&self.failed),
        }
    }
}

fn write_failed() -> CodeModeHostError {
    CodeModeHostError::new("socket write failed")
}

async fn feed_batch<Si, M>(
    sink: &mut Si,
    codec: &mut FrameCodec<M>,
    batch: &mut Vec<String>,
) -> bool
where
    Si: Sink<M> + Unpin,
{
    let ok = match codec {
        FrameCodec::Text(to_text) => {
            let mut ok = true;
            for frame in batch.drain(..) {
                if sink.feed(to_text(frame)).await.is_err() {
                    ok = false;
                    break;
                }
            }
            ok
        }
        FrameCodec::Zstd {
            encoder,
            to_binary,
            max_chunk_bytes,
        } => {
            let mut ok = true;
            for bytes in encoder.encode_batch_chunks(batch, *max_chunk_bytes) {
                if sink.feed(to_binary(bytes)).await.is_err() {
                    ok = false;
                    break;
                }
            }
            ok
        }
    };
    batch.clear();
    ok
}

enum FrameCodec<M> {
    Text(fn(String) -> M),
    Zstd {
        encoder: WireEncoder,
        to_binary: fn(Vec<u8>) -> M,
        max_chunk_bytes: usize,
    },
}

impl<M: Send + 'static> MessageWriter<M> {
    pub fn new<Si>(sink: Si, to_binary: fn(Vec<u8>) -> M) -> (Self, impl Future<Output = ()> + Send)
    where
        Si: Sink<M> + Unpin + Send + 'static,
    {
        Self::new_bounded(sink, to_binary, WIRE_CHUNK_BYTES_MAX)
    }

    pub fn new_bounded<Si>(
        sink: Si,
        to_binary: fn(Vec<u8>) -> M,
        max_chunk_bytes: usize,
    ) -> (Self, impl Future<Output = ()> + Send)
    where
        Si: Sink<M> + Unpin + Send + 'static,
    {
        Self::with_codec(
            sink,
            FrameCodec::Zstd {
                encoder: WireEncoder::new(),
                to_binary,
                max_chunk_bytes: max_chunk_bytes.max(1),
            },
        )
    }

    pub fn new_text<Si>(sink: Si) -> (Self, impl Future<Output = ()> + Send)
    where
        Si: Sink<M> + Unpin + Send + 'static,
        M: From<String>,
    {
        Self::with_codec(sink, FrameCodec::Text(M::from))
    }

    fn with_codec<Si>(
        mut sink: Si,
        mut codec: FrameCodec<M>,
    ) -> (Self, impl Future<Output = ()> + Send)
    where
        Si: Sink<M> + Unpin + Send + 'static,
    {
        let (writes, mut written) =
            mpsc::unbounded_channel::<(Queued<M>, Option<oneshot::Sender<bool>>)>();
        let failed = Arc::new(AtomicBool::new(false));
        let failed_writer = Arc::clone(&failed);
        let writer = async move {
            let mut waiting = Vec::new();
            let mut batch = Vec::new();
            while let Some(write) = written.recv().await {
                let mut wrote = true;
                let mut next = Some(write);
                while let Some((queued, done)) = next.take() {
                    match queued {
                        Queued::Frames(frames) => batch.extend(frames),
                        Queued::Raw(messages) => {
                            if !batch.is_empty() {
                                if wrote {
                                    wrote = feed_batch(&mut sink, &mut codec, &mut batch).await;
                                } else {
                                    batch.clear();
                                }
                            }
                            for message in messages {
                                if wrote && sink.feed(message).await.is_err() {
                                    wrote = false;
                                }
                            }
                        }
                    }
                    waiting.extend(done);
                    next = written.try_recv().ok();
                }
                if !batch.is_empty() {
                    if wrote {
                        wrote = feed_batch(&mut sink, &mut codec, &mut batch).await;
                    } else {
                        batch.clear();
                    }
                }
                wrote = wrote && sink.flush().await.is_ok();
                for done in waiting.drain(..) {
                    let _ = done.send(wrote);
                }
                if !wrote {
                    failed_writer.store(true, Ordering::Release);
                    return;
                }
            }
            let _ = sink.close().await;
        };
        (Self { writes, failed }, writer)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn spawn<Si>(sink: Si, to_binary: fn(Vec<u8>) -> M) -> Self
    where
        Si: Sink<M> + Unpin + Send + 'static,
    {
        Self::spawn_bounded(sink, to_binary, WIRE_CHUNK_BYTES_MAX)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn spawn_bounded<Si>(sink: Si, to_binary: fn(Vec<u8>) -> M, max_chunk_bytes: usize) -> Self
    where
        Si: Sink<M> + Unpin + Send + 'static,
    {
        let (writer, writing) = Self::new_bounded(sink, to_binary, max_chunk_bytes);
        nanocode_platform::spawn_task(writing);
        writer
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn spawn_text<Si>(sink: Si) -> Self
    where
        Si: Sink<M> + Unpin + Send + 'static,
        M: From<String>,
    {
        let (writer, writing) = Self::new_text(sink);
        nanocode_platform::spawn_task(writing);
        writer
    }

    pub async fn send(&self, message: M) -> Result<(), CodeModeHostError> {
        self.write_raw(vec![message]).await
    }

    pub async fn write_frames(&self, frames: Vec<String>) -> Result<(), CodeModeHostError> {
        let (done, written) = oneshot::channel();
        self.writes
            .send((Queued::Frames(frames), Some(done)))
            .map_err(|_| write_failed())?;
        match written.await {
            Ok(true) => Ok(()),
            _ => Err(write_failed()),
        }
    }

    pub fn post_frames(&self, frames: Vec<String>) -> Result<(), CodeModeHostError> {
        if self.failed.load(Ordering::Acquire) {
            return Err(write_failed());
        }
        self.writes
            .send((Queued::Frames(frames), None))
            .map_err(|_| write_failed())
    }

    async fn write_raw(&self, messages: Vec<M>) -> Result<(), CodeModeHostError> {
        let (done, written) = oneshot::channel();
        self.writes
            .send((Queued::Raw(messages), Some(done)))
            .map_err(|_| write_failed())?;
        match written.await {
            Ok(true) => Ok(()),
            _ => Err(write_failed()),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn post(&self, message: M) {
        let _ = self.writes.send((Queued::Raw(vec![message]), None));
    }
}

struct ReaderState {
    rx: Slot<mpsc::UnboundedReceiver<Received>>,
    pending_error: Slot<String>,
}

struct ReceiverGuard<'a> {
    slot: &'a Slot<mpsc::UnboundedReceiver<Received>>,
    rx: Option<mpsc::UnboundedReceiver<Received>>,
}

impl Drop for ReceiverGuard<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.rx.take() {
            self.slot.put(rx);
        }
    }
}

pub struct MessageLink<St, M> {
    stream: Slot<St>,
    reader: OnceCell<ReaderState>,
    writer: MessageWriter<M>,
    max_frame_bytes: Option<usize>,
    resumes: Option<String>,
}

impl<St, M> MessageLink<St, M> {
    pub fn new(
        stream: St,
        writer: MessageWriter<M>,
        max_frame_bytes: Option<usize>,
        resumes: Option<String>,
    ) -> Self {
        Self {
            stream: Slot::new(Some(stream)),
            reader: OnceCell::new(),
            writer,
            max_frame_bytes,
            resumes,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn from_channel(
        rx: mpsc::UnboundedReceiver<Received>,
        writer: MessageWriter<M>,
        max_frame_bytes: Option<usize>,
        resumes: Option<String>,
    ) -> Self {
        let reader = OnceCell::new();
        let _ = reader.set(ReaderState {
            rx: Slot::new(Some(rx)),
            pending_error: Slot::new(None),
        });
        Self {
            stream: Slot::new(None),
            reader,
            writer,
            max_frame_bytes,
            resumes,
        }
    }

    async fn receive_texts<E>(&self) -> Result<Vec<String>, CodeModeHostError>
    where
        St: Stream<Item = Result<String, E>> + Unpin + Send + 'static,
        E: Display + 'static,
    {
        let reader = self
            .reader
            .get_or_try_init(|| std::future::ready(start_reader(self.stream.take())))
            .await
            .map_err(|error| CodeModeHostError::new(error.to_string()))?;
        if let Some(error) = reader.pending_error.take() {
            return Err(CodeModeHostError::new(error));
        }
        let rx = reader
            .rx
            .take()
            .ok_or_else(|| CodeModeHostError::new(READER_STOPPED))?;
        let mut guard = ReceiverGuard {
            slot: &reader.rx,
            rx: Some(rx),
        };
        let rx = guard.rx.as_mut().expect("receiver is held");
        let first = match rx.recv().await {
            Some(Ok(text)) => text,
            Some(Err(error)) => return Err(CodeModeHostError::new(error)),
            None => return Err(CodeModeHostError::new(PEER_CLOSED)),
        };
        let mut frames = vec![first];
        while let Ok(item) = rx.try_recv() {
            match item {
                Ok(text) => frames.push(text),
                Err(error) => {
                    reader.pending_error.put(error);
                    break;
                }
            }
        }
        Ok(frames)
    }
}

impl<St, M, E> RemoteLink for MessageLink<St, M>
where
    St: Stream<Item = Result<String, E>> + Unpin + Send + 'static,
    E: Display + 'static,
    M: From<String> + Send + 'static,
{
    fn send(
        &self,
        frames: Vec<RemoteFrame>,
        delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        self.send_encoded(
            frames.into_iter().map(|frame| (frame, None)).collect(),
            delivery,
        )
    }

    fn send_encoded(
        &self,
        frames: Vec<(RemoteFrame, Option<String>)>,
        delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        Box::pin(async move {
            let limit = self.max_frame_bytes.unwrap_or(usize::MAX);
            let mut texts = Vec::with_capacity(frames.len());
            for (frame, text) in frames {
                let text = match text {
                    Some(text) => text,
                    None => frame
                        .encode(limit)
                        .map_err(|error| CodeModeHostError::unsent(error.to_string()))?,
                };
                texts.push(text);
            }
            match delivery {
                RemoteDelivery::Immediate => self.writer.post_frames(texts),
                RemoteDelivery::Durable => self.writer.write_frames(texts).await,
            }
        })
    }

    fn receive(&self) -> HostFuture<'_, Result<Vec<RemoteFrame>, CodeModeHostError>> {
        Box::pin(async move {
            let limit = self.max_frame_bytes.unwrap_or(usize::MAX);
            let texts = self.receive_texts().await?;
            let mut frames = Vec::with_capacity(texts.len());
            for text in texts {
                frames.push(RemoteFrame::decode(&text, limit)?);
            }
            Ok(frames)
        })
    }

    fn receive_raw(&self) -> Option<HostFuture<'_, Result<Vec<String>, CodeModeHostError>>> {
        Some(Box::pin(self.receive_texts()))
    }

    fn close<'a>(&'a self, _: &'a str) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn max_frame_bytes(&self) -> Option<usize> {
        self.max_frame_bytes
    }

    fn resumes(&self) -> Option<String> {
        self.resumes.clone()
    }
}

fn start_reader<St, E>(stream: Option<St>) -> std::io::Result<ReaderState>
where
    St: Stream<Item = Result<String, E>> + Unpin + Send + 'static,
    E: Display + 'static,
{
    let stream = stream.ok_or_else(|| std::io::Error::other(STREAM_LOST))?;
    let (tx, rx) = mpsc::unbounded_channel();
    spawn_reader(read(stream, tx))?;
    Ok(ReaderState {
        rx: Slot::new(Some(rx)),
        pending_error: Slot::new(None),
    })
}

#[cfg(not(target_family = "wasm"))]
fn spawn_reader(reading: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()> {
    nanocode_platform::Handle::try_current()
        .map_err(std::io::Error::other)?
        .spawn(reading);
    Ok(())
}

#[cfg(target_family = "wasm")]
fn spawn_reader(reading: impl Future<Output = ()> + 'static) -> std::io::Result<()> {
    nanocode_platform::spawn_local(reading);
    Ok(())
}

async fn read<St, E>(mut stream: St, tx: mpsc::UnboundedSender<Received>)
where
    St: Stream<Item = Result<String, E>> + Unpin,
    E: Display,
{
    while let Some(item) = stream.next().await {
        let mapped = item.map_err(|error| error.to_string());
        if tx.send(mapped).is_err() {
            return;
        }
    }
}

pub enum SocketMessage<M> {
    Text(String),
    Binary(Vec<u8>),
    Ping(M),
    Pong,
    Close,
    Invalid(&'static str),
}

#[cfg(not(target_family = "wasm"))]
#[expect(clippy::type_complexity, reason = "the link's boxed message stream")]
#[allow(clippy::too_many_arguments)]
pub fn websocket<St, M, E>(
    stream: St,
    writer: MessageWriter<M>,
    max_frame_bytes: Option<usize>,
    resumes: Option<String>,
    decoder: impl Into<Option<WireDecoder>>,
    classify: fn(M) -> SocketMessage<M>,
    ping: fn() -> M,
    (interval, timeout): (std::time::Duration, std::time::Duration),
) -> (
    MessageLink<nanocode_sync::stream::BoxStream<'static, Result<String, &'static str>>, M>,
    impl Future<Output = &'static str> + Send,
)
where
    St: Stream<Item = Result<M, E>> + Send + 'static,
    M: Send + 'static,
{
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    let mut decoder = decoder.into();
    let start = nanocode_platform::now();
    let answered = Arc::new(AtomicU64::new(0));
    let (replies, pong) = (writer.clone(), Arc::clone(&answered));
    let (tx, rx) = mpsc::unbounded_channel::<Received>();
    nanocode_platform::spawn_task(async move {
        let mut stream = std::pin::pin!(stream);
        while let Some(item) = stream.next().await {
            let message = item.map(classify).map_err(drop);
            match message {
                Ok(SocketMessage::Text(text)) => match decoder.as_ref() {
                    Some(_) => {
                        let _ = tx.send(Err("hand wire requires zstd-stream binary frames".into()));
                        return;
                    }
                    None => {
                        if tx.send(Ok(text)).is_err() {
                            return;
                        }
                    }
                },
                Ok(SocketMessage::Binary(bytes)) => match decoder.as_mut() {
                    Some(decoder) => match decoder.decode(&bytes) {
                        Ok(frames) => {
                            for frame in frames {
                                if tx.send(Ok(frame)).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err.to_string()));
                            return;
                        }
                    },
                    None => {
                        let _ = tx.send(Err("text required".into()));
                        return;
                    }
                },
                Ok(SocketMessage::Ping(reply)) => replies.post(reply),
                Ok(SocketMessage::Pong) => {
                    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    pong.store(elapsed, Ordering::Relaxed);
                }
                Ok(SocketMessage::Invalid(error)) => {
                    let _ = tx.send(Err(error.into()));
                    return;
                }
                Ok(SocketMessage::Close) => {
                    let _ = tx.send(Err(PEER_CLOSED.into()));
                    return;
                }
                Err(()) => {
                    let _ = tx.send(Err("socket read failed".into()));
                    return;
                }
            }
        }
    });
    let link = MessageLink::from_channel(rx, writer.clone(), max_frame_bytes, resumes);
    let heartbeat = async move {
        let mut heartbeat = nanocode_platform::interval(interval);
        loop {
            heartbeat.tick().await;
            let last = start + std::time::Duration::from_millis(answered.load(Ordering::Relaxed));
            if last.elapsed() >= timeout {
                return "heartbeat lost";
            }
            if writer.send(ping()).await.is_err() {
                return "socket write failed";
            }
        }
    };
    (link, heartbeat)
}
