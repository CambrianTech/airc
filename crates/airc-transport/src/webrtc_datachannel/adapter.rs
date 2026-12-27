use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::Stream;
use tokio::sync::{mpsc, watch, Mutex};
use webrtc::data_channel::{DataChannel, DataChannelEvent};

use airc_protocol::{Frame, FrameKind, Subscription};

use crate::transport::{FrameStream, Transport};
use crate::webrtc_datachannel::error::WebRtcDataChannelError;

/// One SCTP message: 16 KiB is the size every WebRTC implementation carries without negotiating a larger
/// `max-message-size`, so a frame is cut into pieces of at most this and reassembled on arrival.
const DATACHANNEL_MESSAGE_BYTES: usize = 16 * 1024;
/// A whole frame's ceiling: the relay's (`relay/adapter.rs` MAX_FRAME_BYTES), so a route change never changes
/// which frames can cross.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// The length prefix each frame carries on the stream.
const LENGTH_PREFIX_BYTES: usize = 4;
const SUBSCRIBER_CHANNEL_DEPTH: usize = 64;

struct SubscriberHandle {
    #[allow(dead_code)]
    id: u64,
    subscription: Subscription,
    tx: mpsc::Sender<Result<Frame, WebRtcDataChannelError>>,
}

/// Where the channel is in its life, published by its own events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelState {
    Connecting,
    Open,
    Closed,
}

struct Inner {
    channel: Arc<dyn DataChannel>,
    state: watch::Sender<ChannelState>,
    subscribers: Mutex<Vec<SubscriberHandle>>,
    next_sub_id: AtomicU64,
    /// Held for a whole frame's pieces.
    writing: Mutex<()>,
}

#[derive(Clone)]
pub struct WebRtcDataChannelAdapter {
    inner: Arc<Inner>,
}

impl WebRtcDataChannelAdapter {
    pub fn new(channel: Arc<dyn DataChannel>) -> Self {
        let adapter = Self {
            inner: Arc::new(Inner {
                channel,
                state: watch::Sender::new(ChannelState::Connecting),
                subscribers: Mutex::new(Vec::new()),
                next_sub_id: AtomicU64::new(0),
                writing: Mutex::new(()),
            }),
        };
        adapter.spawn_poll_loop();
        adapter
    }

    pub fn is_open(&self) -> bool {
        *self.inner.state.borrow() == ChannelState::Open
    }

    /// Resolves when the channel opens (`Ok`) or closes before opening (`Err(NotOpen)`), on the
    /// channel's own events: no deadline, no sampling.
    pub async fn opened(&self) -> Result<(), WebRtcDataChannelError> {
        let mut state = self.inner.state.subscribe();
        let reached = match state
            .wait_for(|state| *state != ChannelState::Connecting)
            .await
        {
            Ok(state) => *state,
            Err(_) => ChannelState::Closed,
        };
        match reached {
            ChannelState::Open => Ok(()),
            ChannelState::Connecting | ChannelState::Closed => Err(WebRtcDataChannelError::NotOpen),
        }
    }

    fn spawn_poll_loop(&self) {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let mut pending: Vec<u8> = Vec::new();
            while let Some(event) = inner.channel.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        inner.state.send_replace(ChannelState::Open);
                    }
                    DataChannelEvent::OnMessage(message) => {
                        // The channel is ordered and reliable: its messages are one byte stream of
                        // length-prefixed frames, each cut into pieces by `send`.
                        pending.extend_from_slice(&message.data);
                        loop {
                            match take_frame(&mut pending) {
                                Ok(Some(frame)) => dispatch_frame(&inner, frame).await,
                                Ok(None) => break,
                                Err(error) => {
                                    // A stream that no longer frames cannot be resynchronized: close it,
                                    // so its holder prunes it and the pair re-offers.
                                    dispatch_error(&inner, error).await;
                                    inner.state.send_replace(ChannelState::Closed);
                                    return;
                                }
                            }
                        }
                    }
                    DataChannelEvent::OnClose => {
                        inner.state.send_replace(ChannelState::Closed);
                        return;
                    }
                    DataChannelEvent::OnError => {
                        dispatch_error(
                            &inner,
                            WebRtcDataChannelError::WebRtc("datachannel error event".to_string()),
                        )
                        .await;
                    }
                    DataChannelEvent::OnClosing
                    | DataChannelEvent::OnBufferedAmountLow
                    | DataChannelEvent::OnBufferedAmountHigh => {}
                }
            }
            inner.state.send_replace(ChannelState::Closed);
        });
    }
}

async fn dispatch_frame(inner: &Arc<Inner>, frame: Frame) {
    let subscribers = {
        let subscribers = inner.subscribers.lock().await;
        subscribers
            .iter()
            .filter(|subscriber| subscriber.subscription.matches(&frame))
            .map(|subscriber| subscriber.tx.clone())
            .collect::<Vec<_>>()
    };

    for tx in subscribers {
        match frame.kind {
            // Lossy: drop on full per the Transport trait.
            FrameKind::Event => {
                let _ = tx.try_send(Ok(frame.clone()));
            }
            // Durable: backpressure (await capacity), as the relay does.
            FrameKind::Message
            | FrameKind::Control
            | FrameKind::Command
            | FrameKind::CommandResult
            | FrameKind::Addressed
            | FrameKind::Receipt => {
                let _ = tx.send(Ok(frame.clone())).await;
            }
        }
    }
}

/// The next whole frame at the front of `pending`, removing its bytes; `None` until all of it has arrived.
fn take_frame(pending: &mut Vec<u8>) -> Result<Option<Frame>, WebRtcDataChannelError> {
    let Some(prefix) = pending.get(..LENGTH_PREFIX_BYTES) else {
        return Ok(None);
    };
    let mut len = [0u8; LENGTH_PREFIX_BYTES];
    len.copy_from_slice(prefix);
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(WebRtcDataChannelError::FrameTooLarge {
            actual: len,
            limit: MAX_FRAME_BYTES,
        });
    }
    let Some(body) = pending.get(LENGTH_PREFIX_BYTES..LENGTH_PREFIX_BYTES + len) else {
        return Ok(None);
    };
    let frame = serde_json::from_slice::<Frame>(body)?;
    pending.drain(..LENGTH_PREFIX_BYTES + len);
    Ok(Some(frame))
}

async fn dispatch_error(inner: &Arc<Inner>, error: WebRtcDataChannelError) {
    let subscribers = {
        let subscribers = inner.subscribers.lock().await;
        subscribers
            .iter()
            .map(|subscriber| subscriber.tx.clone())
            .collect::<Vec<_>>()
    };

    for tx in subscribers {
        let _ = tx.try_send(Err(match &error {
            WebRtcDataChannelError::Json(json) => {
                WebRtcDataChannelError::Json(serde_json::Error::io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    json.to_string(),
                )))
            }
            WebRtcDataChannelError::WebRtc(message) => {
                WebRtcDataChannelError::WebRtc(message.clone())
            }
            WebRtcDataChannelError::NotOpen => WebRtcDataChannelError::NotOpen,
            WebRtcDataChannelError::FrameTooLarge { actual, limit } => {
                WebRtcDataChannelError::FrameTooLarge {
                    actual: *actual,
                    limit: *limit,
                }
            }
        }));
    }
}

#[async_trait]
impl Transport for WebRtcDataChannelAdapter {
    type Error = WebRtcDataChannelError;

    async fn send(&self, frame: Frame) -> Result<(), Self::Error> {
        if !self.is_open() {
            return Err(WebRtcDataChannelError::NotOpen);
        }
        let body = serde_json::to_vec(&frame)?;
        if body.len() > MAX_FRAME_BYTES {
            return Err(WebRtcDataChannelError::FrameTooLarge {
                actual: body.len(),
                limit: MAX_FRAME_BYTES,
            });
        }
        let mut stream = Vec::with_capacity(LENGTH_PREFIX_BYTES + body.len());
        stream.extend_from_slice(&(body.len() as u32).to_be_bytes());
        stream.extend_from_slice(&body);
        // One sender at a time: pieces of two frames must never interleave on the stream.
        let _writing = self.inner.writing.lock().await;
        for piece in stream.chunks(DATACHANNEL_MESSAGE_BYTES) {
            self.inner
                .channel
                .send(bytes::BytesMut::from(piece))
                .await
                .map_err(|error| WebRtcDataChannelError::WebRtc(error.to_string()))?;
        }
        Ok(())
    }

    async fn subscribe(
        &self,
        subscription: Subscription,
    ) -> Result<FrameStream<Self::Error>, Self::Error> {
        let (tx, rx) = mpsc::channel(SUBSCRIBER_CHANNEL_DEPTH);
        let id = self.inner.next_sub_id.fetch_add(1, Ordering::Relaxed);
        self.inner.subscribers.lock().await.push(SubscriberHandle {
            id,
            subscription,
            tx,
        });
        let stream = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(Box::pin(stream) as Pin<Box<dyn Stream<Item = _> + Send>>)
    }
}
