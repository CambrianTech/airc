//! A blob in pieces: the holder reads one piece of a stored blob, the receiver assembles pieces into one buffer sized
//! by the reference, and only a whole, verified assembly reaches the store.
//!
//! The pieces' size is the carrier's to choose (what one frame on the route holds after its sealing overhead); this
//! module only enforces that every piece but the last is exactly that size, that the last ends at the reference's
//! size, and that nothing is allocated beyond the reference's size or the caller's limit.

use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};

use serde::{Deserialize, Serialize};

use crate::{BlobError, ContentAddressedStore, ContentHash, FsStore, MediaRef};

/// Which piece of a blob, at a fixed piece size: piece `index` covers `[index * size, min((index + 1) * size, len))`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Piece {
    pub index: u32,
    pub size: u32,
}

/// Why a piece does not fit the blob it claims to belong to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PieceRefusal {
    #[error("piece size is zero")]
    ZeroSize,
    #[error("piece {index} starts past the blob's {len} bytes")]
    PastEnd { index: u32, len: u64 },
    #[error("piece {index} carries {actual} bytes, the blob's layout says {expected}")]
    WrongLength {
        index: u32,
        expected: u64,
        actual: u64,
    },
    #[error("piece size {size} differs from the assembly's {expected}")]
    OtherLayout { size: u32, expected: u32 },
}

impl Piece {
    /// The bytes this piece covers in a blob of `len` bytes.
    pub fn span(self, len: u64) -> Result<(u64, u64), PieceRefusal> {
        if self.size == 0 {
            return Err(PieceRefusal::ZeroSize);
        }
        let start = u64::from(self.index) * u64::from(self.size);
        // a zero-length blob has one empty piece, index 0
        if start >= len && !(len == 0 && self.index == 0) {
            return Err(PieceRefusal::PastEnd {
                index: self.index,
                len,
            });
        }
        Ok((start, (start + u64::from(self.size)).min(len)))
    }

    /// How many pieces of `size` a blob of `len` bytes has (one for an empty blob).
    pub fn count(len: u64, size: u32) -> Result<u32, PieceRefusal> {
        if size == 0 {
            return Err(PieceRefusal::ZeroSize);
        }
        let count = len.div_ceil(u64::from(size)).max(1);
        u32::try_from(count).map_err(|_| PieceRefusal::PastEnd {
            index: u32::MAX,
            len,
        })
    }
}

impl FsStore {
    /// Read one piece of the stored blob `reference` names into `out` (cleared first). The stored file must be exactly
    /// the reference's size; its digest is the receiver's to verify over the whole assembly, so a piece never costs a
    /// whole-blob hash.
    pub fn read_piece(
        &self,
        reference: &MediaRef,
        piece: Piece,
        out: &mut Vec<u8>,
    ) -> Result<(), BlobError> {
        let (start, end) = piece
            .span(reference.size_bytes)
            .map_err(|refusal| BlobError::Io(refusal.to_string()))?;
        let path = self.path_for(&reference.hash);
        let mut file = fs::File::open(&path).map_err(|error| match error.kind() {
            ErrorKind::NotFound => BlobError::NotFound {
                hash: reference.hash.clone(),
            },
            _ => BlobError::Io(format!("open {path:?}: {error}")),
        })?;
        let stored = file
            .metadata()
            .map_err(|error| BlobError::Io(format!("stat {path:?}: {error}")))?
            .len();
        if stored != reference.size_bytes {
            return Err(BlobError::SizeMismatch {
                expected_bytes: reference.size_bytes,
                actual_bytes: stored,
            });
        }
        file.seek(SeekFrom::Start(start))
            .map_err(|error| BlobError::Io(format!("seek {path:?}: {error}")))?;
        out.clear();
        let want = end - start;
        let got = file
            .take(want)
            .read_to_end(out)
            .map_err(|error| BlobError::Io(format!("read {path:?}: {error}")))?;
        if got as u64 != want {
            return Err(BlobError::SizeMismatch {
                expected_bytes: reference.size_bytes,
                actual_bytes: start + got as u64,
            });
        }
        Ok(())
    }
}

/// What accepting a piece did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepted {
    /// The piece was new and is now held.
    Held,
    /// The same piece was already held with the same bytes (a duplicate answer).
    Duplicate,
}

/// Why an assembly refused a piece or could not finish.
#[derive(Debug, thiserror::Error)]
pub enum AssemblyRefusal {
    #[error(transparent)]
    Piece(#[from] PieceRefusal),
    #[error("piece {index} was already held with different bytes")]
    Conflicting { index: u32 },
    #[error("{missing} of {count} pieces are still missing")]
    Incomplete { missing: u32, count: u32 },
    #[error(transparent)]
    Blob(#[from] BlobError),
}

/// The receiver's side of one blob: a buffer of exactly the reference's size, allocated only after the size passed the
/// caller's limit, and which pieces of it are held. Dropping it discards every partial byte; nothing reaches the store
/// until [`Assembly::finish`] verifies the whole.
#[derive(Debug)]
pub struct Assembly {
    reference: MediaRef,
    piece_size: u32,
    bytes: Vec<u8>,
    held: Vec<bool>,
    missing: u32,
}

impl Assembly {
    /// Refuses before allocating when the reference is larger than `limit_bytes`.
    pub fn new(
        reference: MediaRef,
        piece_size: u32,
        limit_bytes: u64,
    ) -> Result<Self, AssemblyRefusal> {
        reference.check_read_limit(limit_bytes)?;
        let count = Piece::count(reference.size_bytes, piece_size)?;
        let len =
            usize::try_from(reference.size_bytes).map_err(|_| BlobError::ReadLimitExceeded {
                actual_bytes: reference.size_bytes,
                limit_bytes,
            })?;
        Ok(Self {
            reference,
            piece_size,
            bytes: vec![0; len],
            held: vec![false; count as usize],
            missing: count,
        })
    }

    pub fn reference(&self) -> &MediaRef {
        &self.reference
    }

    /// The pieces not yet held, lowest first.
    pub fn missing(&self) -> impl Iterator<Item = Piece> + '_ {
        let size = self.piece_size;
        self.held
            .iter()
            .enumerate()
            .filter(|(_, held)| !**held)
            .map(move |(index, _)| Piece {
                index: index as u32,
                size,
            })
    }

    pub fn is_complete(&self) -> bool {
        self.missing == 0
    }

    /// Hold one piece's bytes. A piece of another layout, or of the wrong length, is refused; the same piece twice with
    /// the same bytes is a duplicate, with different bytes a conflict (the holder's copy changed under it).
    pub fn accept(&mut self, piece: Piece, bytes: &[u8]) -> Result<Accepted, AssemblyRefusal> {
        if piece.size != self.piece_size {
            return Err(PieceRefusal::OtherLayout {
                size: piece.size,
                expected: self.piece_size,
            }
            .into());
        }
        let (start, end) = piece.span(self.reference.size_bytes)?;
        if bytes.len() as u64 != end - start {
            return Err(PieceRefusal::WrongLength {
                index: piece.index,
                expected: end - start,
                actual: bytes.len() as u64,
            }
            .into());
        }
        // span bounds start..end within the reference's size, which is the buffer's length
        let slot = &mut self.bytes[start as usize..end as usize];
        let index = piece.index as usize;
        if self.held[index] {
            return if slot == bytes {
                Ok(Accepted::Duplicate)
            } else {
                Err(AssemblyRefusal::Conflicting { index: piece.index })
            };
        }
        slot.copy_from_slice(bytes);
        self.held[index] = true;
        self.missing -= 1;
        Ok(Accepted::Held)
    }

    /// Verify the whole against the reference (size, then SHA-256) and store it atomically. An incomplete or mismatched
    /// assembly stores nothing.
    pub fn finish(self, store: &FsStore) -> Result<ContentHash, AssemblyRefusal> {
        if self.missing > 0 {
            return Err(AssemblyRefusal::Incomplete {
                missing: self.missing,
                count: self.held.len() as u32,
            });
        }
        self.reference
            .verify(&self.bytes, self.reference.size_bytes)?;
        Ok(store.put(&self.bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, FsStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(dir.path().join("blobs")).unwrap();
        (dir, store)
    }

    fn reference(bytes: &[u8]) -> MediaRef {
        MediaRef {
            hash: ContentHash::from_bytes(bytes),
            size_bytes: bytes.len() as u64,
            mime: None,
        }
    }

    // what this catches: a blob moved piece by piece arrives byte-identical whatever order the pieces come in and
    // whatever duplicates arrive, and only the finished, verified whole is stored (a partial never is).
    #[test]
    fn pieces_in_any_order_with_duplicates_assemble_the_stored_blob() {
        let (_a, holder) = store();
        let (_b, receiver) = store();
        let bytes: Vec<u8> = (0..24_489u32).map(|i| (i * 31 % 251) as u8).collect();
        let reference = reference(&bytes);
        holder.put(&bytes).unwrap();
        let size = 4096;
        let mut assembly = Assembly::new(reference.clone(), size, 1 << 20).unwrap();
        let count = Piece::count(reference.size_bytes, size).unwrap();
        assert_eq!(count, 6);
        let mut piece = Vec::new();
        let mut duplicates = 0;
        for index in (0..count).rev().chain([2, 5]) {
            holder
                .read_piece(&reference, Piece { index, size }, &mut piece)
                .unwrap();
            if assembly.accept(Piece { index, size }, &piece).unwrap() == Accepted::Duplicate {
                duplicates += 1;
            }
        }
        assert_eq!(duplicates, 2);
        assert_eq!(assembly.missing().count(), 0);
        assert!(!receiver.exists(&reference.hash).unwrap());
        assert_eq!(assembly.finish(&receiver).unwrap(), reference.hash);
        assert_eq!(
            receiver
                .get_verified(&reference, reference.size_bytes)
                .unwrap(),
            bytes
        );
    }

    // what this catches: the receiver refuses before allocating anything when the reference exceeds its limit, and an
    // assembly missing a piece stores nothing.
    #[test]
    fn oversize_refuses_before_allocation_and_a_partial_stores_nothing() {
        let (_b, receiver) = store();
        let big = MediaRef {
            hash: ContentHash::from_bytes(b"x"),
            size_bytes: u64::MAX,
            mime: None,
        };
        assert!(matches!(
            Assembly::new(big, 4096, 1 << 20),
            Err(AssemblyRefusal::Blob(BlobError::ReadLimitExceeded { .. }))
        ));
        let bytes = vec![7u8; 10_000];
        let reference = reference(&bytes);
        let mut assembly = Assembly::new(reference.clone(), 4096, 1 << 20).unwrap();
        assembly
            .accept(
                Piece {
                    index: 0,
                    size: 4096,
                },
                &bytes[..4096],
            )
            .unwrap();
        assert!(matches!(
            assembly.finish(&receiver),
            Err(AssemblyRefusal::Incomplete {
                missing: 2,
                count: 3
            })
        ));
        assert!(!receiver.exists(&reference.hash).unwrap());
    }

    // what this catches: a piece of the wrong length, another layout, past the end, or the same index with changed
    // bytes is refused, and a whole whose bytes do not hash to the reference is refused at finish and not stored.
    #[test]
    fn malformed_conflicting_and_forged_pieces_are_refused() {
        let (_b, receiver) = store();
        let bytes = vec![1u8; 5000];
        let reference = reference(&bytes);
        let mut assembly = Assembly::new(reference.clone(), 4096, 1 << 20).unwrap();
        assert!(matches!(
            assembly.accept(
                Piece {
                    index: 1,
                    size: 4096
                },
                &bytes[..10]
            ),
            Err(AssemblyRefusal::Piece(PieceRefusal::WrongLength { .. }))
        ));
        assert!(matches!(
            assembly.accept(
                Piece {
                    index: 0,
                    size: 1024
                },
                &bytes[..1024]
            ),
            Err(AssemblyRefusal::Piece(PieceRefusal::OtherLayout { .. }))
        ));
        assert!(matches!(
            assembly.accept(
                Piece {
                    index: 2,
                    size: 4096
                },
                &[]
            ),
            Err(AssemblyRefusal::Piece(PieceRefusal::PastEnd { .. }))
        ));
        assembly
            .accept(
                Piece {
                    index: 0,
                    size: 4096,
                },
                &bytes[..4096],
            )
            .unwrap();
        assert!(matches!(
            assembly.accept(
                Piece {
                    index: 0,
                    size: 4096
                },
                &vec![2u8; 4096]
            ),
            Err(AssemblyRefusal::Conflicting { index: 0 })
        ));
        assembly
            .accept(
                Piece {
                    index: 1,
                    size: 4096,
                },
                &vec![9u8; 904],
            )
            .unwrap();
        assert!(matches!(
            assembly.finish(&receiver),
            Err(AssemblyRefusal::Blob(BlobError::HashMismatch { .. }))
        ));
        assert!(!receiver.exists(&reference.hash).unwrap());
    }

    // what this catches: the holder serves a piece only from a stored file of exactly the reference's size, so a
    // reference naming the wrong size, or a blob it does not hold, is a typed refusal, not a short or empty piece.
    #[test]
    fn the_holder_refuses_a_piece_of_a_wrong_size_or_missing_blob() {
        let (_a, holder) = store();
        let bytes = vec![3u8; 100];
        let reference = reference(&bytes);
        let mut piece = Vec::new();
        assert!(matches!(
            holder.read_piece(&reference, Piece { index: 0, size: 64 }, &mut piece),
            Err(BlobError::NotFound { .. })
        ));
        holder.put(&bytes).unwrap();
        let wrong = MediaRef {
            size_bytes: 99,
            ..reference.clone()
        };
        assert!(matches!(
            holder.read_piece(&wrong, Piece { index: 0, size: 64 }, &mut piece),
            Err(BlobError::SizeMismatch { .. })
        ));
        holder
            .read_piece(&reference, Piece { index: 1, size: 64 }, &mut piece)
            .unwrap();
        assert_eq!(piece.len(), 36);
    }
}
