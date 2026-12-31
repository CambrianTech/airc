#[derive(Debug)]
pub enum WebRtcDataChannelError {
    Link(airc_protocol::LinkError),
    WebRtc(String),
    NotOpen,
    FrameTooLarge { actual: usize, limit: usize },
}

impl std::fmt::Display for WebRtcDataChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Link(error) => write!(f, "webrtc datachannel frame parse: {error}"),
            Self::WebRtc(error) => write!(f, "webrtc datachannel error: {error}"),
            Self::NotOpen => f.write_str("webrtc datachannel is not open"),
            Self::FrameTooLarge { actual, limit } => {
                write!(
                    f,
                    "webrtc datachannel frame size {actual} exceeds limit {limit}"
                )
            }
        }
    }
}

impl std::error::Error for WebRtcDataChannelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Link(error) => Some(error),
            Self::WebRtc(_) | Self::NotOpen | Self::FrameTooLarge { .. } => None,
        }
    }
}

impl From<airc_protocol::LinkError> for WebRtcDataChannelError {
    fn from(error: airc_protocol::LinkError) -> Self {
        Self::Link(error)
    }
}
