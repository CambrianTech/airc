//! A file through the store without ever being held whole in memory.
//!
//! `put` and `get` take and return every byte of a blob at once, which is right for a patch and
//! wrong for a model file. A transfer between peers needs three more things of the same store:
//! a file enters by path ([`FsStore::put_file`]), leaves in bounded blocks
//! ([`FsStore::read_block`]), and arrives in order into a part that survives a broken route
//! ([`FsStore::receive`]), becoming a blob only when every byte hashes to its reference.
//!
//! A part lives beside its blob as `<aa>/<rest>.part`. Its length is the receiver's position:
//! a resumed transfer re-reads it once to rebuild the running hash and asks the sender for the
//! next byte, so nothing verified is sent twice. An abandoned part is the GC's
//! (`gc::run`, by age), never a second store.

use crate::{BlobError, ContentHash, FsStore, MediaRef};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// What asking to receive a blob found.
pub enum Arrival {
    /// The store already holds it, verified: nothing to transfer.
    Held,
    /// A part to append blocks to, at `Receiving::held` bytes.
    Receiving(Box<Receiving>),
}

/// A blob on its way in: blocks append in order, and `finish` makes it a blob.
pub struct Receiving {
    reference: MediaRef,
    part: PathBuf,
    blob: PathBuf,
    file: fs::File,
    hasher: Sha256,
    held: u64,
}

impl Receiving {
    /// Bytes verified so far in order: the offset of the next block to ask for.
    pub fn held(&self) -> u64 {
        self.held
    }

    pub fn reference(&self) -> &MediaRef {
        &self.reference
    }

    /// Whether every byte the reference names has arrived.
    pub fn complete(&self) -> bool {
        self.held == self.reference.size_bytes
    }

    /// Append the block that starts at `offset`. A block from anywhere but the part's end is
    /// refused and changes nothing, so a repeated or reordered block can never corrupt it.
    pub fn append(&mut self, offset: u64, block: &[u8]) -> Result<u64, BlobError> {
        if offset != self.held {
            return Err(BlobError::OutOfOrder {
                expected_offset: self.held,
                offered_offset: offset,
            });
        }
        let after = self.held.saturating_add(block.len() as u64);
        if after > self.reference.size_bytes {
            return Err(BlobError::SizeMismatch {
                expected_bytes: self.reference.size_bytes,
                actual_bytes: after,
            });
        }
        self.file
            .write_all(block)
            .map_err(|error| BlobError::Io(format!("write {:?}: {error}", self.part)))?;
        self.hasher.update(block);
        self.held = after;
        Ok(after)
    }

    /// Make the part a blob. Short of its size it stays a part (resumable) and says so; with
    /// every byte in but the wrong hash it is deleted, because no later block can repair it.
    pub fn finish(self) -> Result<MediaRef, BlobError> {
        if self.held != self.reference.size_bytes {
            return Err(BlobError::SizeMismatch {
                expected_bytes: self.reference.size_bytes,
                actual_bytes: self.held,
            });
        }
        let actual = ContentHash::from_digest(self.hasher.finalize().into());
        if actual != self.reference.hash {
            remove(&self.part)?;
            return Err(BlobError::HashMismatch {
                expected: self.reference.hash,
                actual,
            });
        }
        self.file
            .sync_all()
            .map_err(|error| BlobError::Io(format!("fsync {:?}: {error}", self.part)))?;
        fs::rename(&self.part, &self.blob).map_err(|error| {
            BlobError::Io(format!(
                "rename {:?} -> {:?}: {error}",
                self.part, self.blob
            ))
        })?;
        Ok(self.reference)
    }
}

impl FsStore {
    /// Store the file at `source` under its hash, reading it once in bounded buffers.
    pub fn put_file(&self, source: &Path) -> Result<MediaRef, BlobError> {
        let mut input = fs::File::open(source)
            .map_err(|error| BlobError::Io(format!("open {source:?}: {error}")))?;
        let incoming = self.incoming_path();
        let mut output = fs::File::create(&incoming)
            .map_err(|error| BlobError::Io(format!("create {incoming:?}: {error}")))?;
        let copied = copy_hashing(&mut input, &mut output, source);
        let (hash, size_bytes) = match copied {
            Ok(copied) => copied,
            Err(error) => {
                remove(&incoming)?;
                return Err(error);
            }
        };
        output
            .sync_all()
            .map_err(|error| BlobError::Io(format!("fsync {incoming:?}: {error}")))?;
        drop(output);
        let reference = MediaRef {
            hash,
            size_bytes,
            mime: None,
        };
        let blob = self.path_for(&reference.hash);
        if blob.exists() {
            // the same content is already here: keep the verified copy, drop this one
            remove(&incoming)?;
            self.read_verified_into(&reference, size_bytes, &mut std::io::sink())?;
            return Ok(reference);
        }
        make_parent(&blob)?;
        fs::rename(&incoming, &blob)
            .map_err(|error| BlobError::Io(format!("rename {incoming:?} -> {blob:?}: {error}")))?;
        Ok(reference)
    }

    /// At most `limit` bytes of the blob from `offset`; empty exactly at its end. An offset
    /// past the end is the caller's mistake and is refused, never answered as an empty block.
    pub fn read_block(
        &self,
        reference: &MediaRef,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, BlobError> {
        if offset > reference.size_bytes {
            return Err(BlobError::OutOfOrder {
                expected_offset: reference.size_bytes,
                offered_offset: offset,
            });
        }
        let path = self.path_for(&reference.hash);
        let mut file = fs::File::open(&path).map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                BlobError::NotFound {
                    hash: reference.hash.clone(),
                }
            } else {
                BlobError::Io(format!("open {path:?}: {error}"))
            }
        })?;
        let actual_bytes = file
            .metadata()
            .map_err(|error| BlobError::Io(format!("stat {path:?}: {error}")))?
            .len();
        if actual_bytes != reference.size_bytes {
            return Err(BlobError::SizeMismatch {
                expected_bytes: reference.size_bytes,
                actual_bytes,
            });
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| BlobError::Io(format!("seek {path:?}: {error}")))?;
        let take = (reference.size_bytes - offset).min(limit as u64);
        let mut block = Vec::with_capacity(take as usize);
        file.take(take)
            .read_to_end(&mut block)
            .map_err(|error| BlobError::Io(format!("read {path:?}: {error}")))?;
        if block.len() as u64 != take {
            return Err(BlobError::SizeMismatch {
                expected_bytes: reference.size_bytes,
                actual_bytes: offset + block.len() as u64,
            });
        }
        Ok(block)
    }

    /// Begin or resume receiving `reference`. A part left by an earlier attempt is re-read once
    /// to rebuild its hash; one longer than its reference cannot be this blob: it is deleted and
    /// this attempt refused, so the next one starts clean.
    pub fn receive(&self, reference: MediaRef) -> Result<Arrival, BlobError> {
        let blob = self.path_for(&reference.hash);
        if blob.exists() {
            self.read_verified_into(&reference, reference.size_bytes, &mut std::io::sink())?;
            return Ok(Arrival::Held);
        }
        make_parent(&blob)?;
        let part = blob.with_extension("part");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&part)
            .map_err(|error| BlobError::Io(format!("open {part:?}: {error}")))?;
        let mut hasher = Sha256::new();
        let mut held = 0u64;
        let mut buffer = vec![0u8; BUFFER_BYTES];
        loop {
            let count = match file.read(&mut buffer) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => {
                    result.map_err(|error| BlobError::Io(format!("read {part:?}: {error}")))?
                }
            };
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            held += count as u64;
        }
        if held > reference.size_bytes {
            // it can never become this blob, and left in place it would refuse every later attempt
            drop(file);
            remove(&part)?;
            return Err(BlobError::SizeMismatch {
                expected_bytes: reference.size_bytes,
                actual_bytes: held,
            });
        }
        Ok(Arrival::Receiving(Box::new(Receiving {
            reference,
            part,
            blob,
            file,
            hasher,
            held,
        })))
    }

    /// Copy the verified blob out to `to` (through a sibling, renamed in when whole).
    pub fn export(&self, reference: &MediaRef, to: &Path) -> Result<(), BlobError> {
        let staged = to.with_extension(format!("airc-part.{}", std::process::id()));
        let mut output = fs::File::create(&staged)
            .map_err(|error| BlobError::Io(format!("create {staged:?}: {error}")))?;
        if let Err(error) = self.read_verified_into(reference, reference.size_bytes, &mut output) {
            remove(&staged)?;
            return Err(error);
        }
        output
            .sync_all()
            .map_err(|error| BlobError::Io(format!("fsync {staged:?}: {error}")))?;
        fs::rename(&staged, to)
            .map_err(|error| BlobError::Io(format!("rename {staged:?} -> {to:?}: {error}")))
    }
}

/// One read buffer of a streaming copy or re-hash.
const BUFFER_BYTES: usize = 1 << 20;

fn copy_hashing(
    input: &mut impl Read,
    output: &mut impl Write,
    source: &Path,
) -> Result<(ContentHash, u64), BlobError> {
    let mut hasher = Sha256::new();
    let mut size_bytes = 0u64;
    let mut buffer = vec![0u8; BUFFER_BYTES];
    loop {
        let count = match input.read(&mut buffer) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => result.map_err(|error| BlobError::Io(format!("read {source:?}: {error}")))?,
        };
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|error| BlobError::Io(format!("write from {source:?}: {error}")))?;
        size_bytes += count as u64;
    }
    Ok((
        ContentHash::from_digest(hasher.finalize().into()),
        size_bytes,
    ))
}

fn make_parent(path: &Path) -> Result<(), BlobError> {
    match path.parent() {
        Some(parent) => fs::create_dir_all(parent)
            .map_err(|error| BlobError::Io(format!("create_dir_all {parent:?}: {error}"))),
        None => Err(BlobError::Io(format!("{path:?} has no parent directory"))),
    }
}

fn remove(path: &Path) -> Result<(), BlobError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BlobError::Io(format!("remove {path:?}: {error}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fresh(name: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "airc-blobs-transfer-{}-{}-{name}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("test dir");
        dir
    }

    /// Bytes no single buffer or block boundary lines up with.
    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 + i / 251) as u8).collect()
    }

    fn receiving(store: &FsStore, reference: &MediaRef) -> Receiving {
        match store.receive(reference.clone()).expect("receive") {
            Arrival::Receiving(receiving) => *receiving,
            Arrival::Held => panic!("test: the store does not hold it yet"),
        }
    }

    // what this catches: a transfer that restarts from zero after a broken route, or one that
    // lands a blob whose bytes differ from the sender's file. The receiver stops mid-file, a new
    // attempt resumes at the byte it held, and the exported file equals the source.
    #[test]
    fn a_file_crosses_two_stores_in_blocks_and_resumes_where_it_broke() {
        let dir = fresh("resume");
        let bytes = content(3 * BUFFER_BYTES + 12_345);
        let source = dir.join("model.gguf");
        fs::write(&source, &bytes).expect("source");
        let sender = FsStore::new(dir.join("sender")).expect("sender");
        let receiver = FsStore::new(dir.join("receiver")).expect("receiver");
        let reference = sender.put_file(&source).expect("put_file");
        assert_eq!(reference.size_bytes, bytes.len() as u64);
        assert_eq!(reference.hash, ContentHash::from_bytes(&bytes));

        const BLOCK: usize = 700_001;
        let mut first = receiving(&receiver, &reference);
        for _ in 0..2 {
            let block = sender
                .read_block(&reference, first.held(), BLOCK)
                .expect("block");
            first.append(first.held(), &block).expect("append");
        }
        let broke_at = first.held();
        assert_eq!(broke_at, 2 * BLOCK as u64);
        drop(first); // the route broke

        let mut resumed = receiving(&receiver, &reference);
        assert_eq!(
            resumed.held(),
            broke_at,
            "a resumed part starts where it broke"
        );
        while !resumed.complete() {
            let block = sender
                .read_block(&reference, resumed.held(), BLOCK)
                .expect("block");
            resumed.append(resumed.held(), &block).expect("append");
        }
        assert_eq!(resumed.finish().expect("finish"), reference);
        assert!(matches!(
            receiver.receive(reference.clone()).expect("again"),
            Arrival::Held
        ));
        let out = dir.join("out.gguf");
        receiver.export(&reference, &out).expect("export");
        assert_eq!(fs::read(&out).expect("out"), bytes);
    }

    // what this catches: a repeated or reordered block silently appended (a corrupt part that
    // only fails at the end, after the whole file was sent), and a part with every byte in but
    // the wrong content kept as resumable when no block can repair it.
    #[test]
    fn a_block_out_of_order_changes_nothing_and_wrong_content_is_never_a_blob() {
        let dir = fresh("refusals");
        let bytes = content(10_000);
        let store = FsStore::new(dir.join("store")).expect("store");
        let reference = MediaRef {
            hash: ContentHash::from_bytes(&bytes),
            size_bytes: bytes.len() as u64,
            mime: None,
        };
        let mut part = receiving(&store, &reference);
        part.append(0, &bytes[..4_000]).expect("first");
        assert!(matches!(
            part.append(0, &bytes[..4_000]),
            Err(BlobError::OutOfOrder {
                expected_offset: 4_000,
                offered_offset: 0
            })
        ));
        assert!(matches!(
            part.append(4_000, &bytes[..7_000]),
            Err(BlobError::SizeMismatch { .. })
        ));
        assert_eq!(part.held(), 4_000);
        let wrong = vec![0u8; 6_000];
        part.append(4_000, &wrong)
            .expect("wrong bytes, right length");
        assert!(matches!(part.finish(), Err(BlobError::HashMismatch { .. })));
        assert_eq!(
            receiving(&store, &reference).held(),
            0,
            "the unrepairable part is gone"
        );
        assert!(matches!(
            store.read_block(&reference, 0, 16),
            Err(BlobError::NotFound { .. })
        ));
    }
}
