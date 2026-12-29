//! How a [`Frame`] crosses a network link: the one codec every transport and
//! the relay use, under their own length prefix.
//!
//! JSON writes each byte of a binary body as a decimal number and a comma, so
//! a link that writes it sends a picture or a sealed command several times
//! over. CBOR writes the bytes themselves. A reader takes both, told apart by
//! the first byte (a JSON frame opens with `{`; a CBOR map never does). A
//! writer keeps JSON until every node reads CBOR: a node that cannot read a
//! frame closes the connection, so the reader ships first and
//! [`Frame::to_link`] changes in a later release.

use crate::envelope::Frame;

/// Why link bytes did not become a frame, or a frame did not become bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkError(String);

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "link frame: {}", self.0)
    }
}

impl std::error::Error for LinkError {}

impl Frame {
    pub fn to_link(&self) -> Result<Vec<u8>, LinkError> {
        serde_json::to_vec(self).map_err(|error| LinkError(error.to_string()))
    }

    pub fn from_link(bytes: &[u8]) -> Result<Self, LinkError> {
        match bytes.first() {
            Some(b'{') => {
                serde_json::from_slice(bytes).map_err(|error| LinkError(error.to_string()))
            }
            Some(_) => ciborium::from_reader(bytes).map_err(|error| LinkError(error.to_string())),
            None => Err(LinkError("empty".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addressed::{AddressedKind, AddressedWire, SealedInner};
    use crate::envelope::{Envelope, FrameKind};
    use crate::session::SealedFrame;
    use crate::signature::Signature;
    use airc_core::{transcript::MentionTarget, Body, ClientId, EventId, Headers, PeerId, RoomId};

    fn carrying(body: Body) -> Frame {
        Frame {
            kind: FrameKind::Addressed,
            envelope: Envelope {
                event_id: EventId::from_u128(1),
                sender: PeerId::from_u128(2),
                sender_client: ClientId::from_u128(3),
                channel: RoomId::from_u128(4),
                target: MentionTarget::Peer(PeerId::from_u128(5)),
                lamport: 6,
                occurred_at_ms: 7,
                reply_to: None,
                headers: Headers::new(),
                body: Some(body),
                media: Vec::new(),
                signature: Signature::Unsigned,
            },
        }
    }

    fn cbor(value: &impl serde::Serialize) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::into_writer(value, &mut bytes).expect("encodes");
        bytes
    }

    // what this catches: a node that reads only the format it writes, so the release that changes the writer cuts
    // it off from every node still on this one.
    #[test]
    fn a_reader_takes_the_frame_in_either_format() {
        for body in [Body::Binary(vec![0, 24, 123, 255]), Body::text("said")] {
            let frame = carrying(body);
            assert_eq!(
                Frame::from_link(&frame.to_link().expect("writes")),
                Ok(frame.clone())
            );
            assert_eq!(Frame::from_link(&cbor(&frame)), Ok(frame));
        }
        assert!(Frame::from_link(b"").is_err());
        assert!(Frame::from_link(b"{\"kind\":").is_err());
    }

    // what this catches: a layer that writes bytes as a list of numbers. Each one nearly doubles what the layer
    // inside it wrote, so a sealed 640x480 picture (460,800 bytes) grew 3.6 times before the link wrote it.
    #[test]
    fn bytes_are_written_as_bytes_at_every_layer() {
        let picture = vec![200; 460_800];
        let small = |bytes: usize| bytes < picture.len() + 1024;
        let plain = SealedInner {
            kind: AddressedKind::Command,
            correlation: uuid::Uuid::nil(),
            headers: Headers::new(),
            body: Body::Binary(picture.clone()),
        }
        .to_plaintext()
        .expect("encodes");
        assert!(small(plain.len()), "plaintext {}", plain.len());
        let sealed = AddressedWire::Sealed(SealedFrame {
            counter: 1,
            ciphertext: plain,
        })
        .to_body()
        .expect("encodes");
        let Body::Binary(wire) = &sealed else {
            panic!("an addressed body is binary")
        };
        assert!(small(wire.len()), "sealed {}", wire.len());
        let enveloped = cbor(&carrying(sealed)).len();
        assert!(small(enveloped), "frame {enveloped}");
    }
}
