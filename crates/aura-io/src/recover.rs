//! Reading a take that was never finished (Slice 17A, `09-memory-plan.md`).
//!
//! [`crate::WavWriter`] writes a placeholder header (`data` size 0) and patches the sizes
//! when it finishes. A crash, a power loss or a cable pull skips that, leaving a file full
//! of audio whose header says it is empty. This module recognises that signature and lets
//! the decoder see corrected size fields, without ever writing to the file: recovery is a
//! read-time view, so the source stays immutable (D-02) and a read-only folder works.
//!
//! Only `data` size 0 is recovered. A header that declares more audio than the file holds
//! is a truncated copy, not an unfinished take, and stays an error.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use symphonia::core::io::MediaSource;

/// Offset of the RIFF size field.
const RIFF_SIZE_AT: u64 = 4;

/// First chunk after the 12-byte `RIFF....WAVE` prefix.
const FIRST_CHUNK_AT: u64 = 12;

/// Size fields that make an unfinished take readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Patch {
    /// RIFF size as it should have been written.
    riff_size: u32,
    /// Offset of the `data` chunk's size field.
    data_size_at: u64,
    /// `data` size as it should have been written, whole frames only.
    data_size: u32,
}

/// Look for the unfinished-take signature in the WAV at `path`.
///
/// Returns `Ok(None)` for a finished file, a file that is not a WAV, or one with no audio
/// bytes after the header, so callers fall through to their normal error handling.
pub(crate) fn find_unfinished(path: &Path) -> io::Result<Option<Patch>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut prefix = [0u8; 12];
    if file.read_exact(&mut prefix).is_err()
        || &prefix[0..4] != b"RIFF"
        || &prefix[8..12] != b"WAVE"
    {
        return Ok(None);
    }

    let mut frame_bytes = 0u64;
    let mut at = FIRST_CHUNK_AT;
    while at + 8 <= len {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head)?;
        let size = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
        let body = at + 8;

        match &head[0..4] {
            b"fmt " if size >= 14 => {
                let mut fmt = [0u8; 14];
                file.read_exact(&mut fmt)?;
                frame_bytes = u64::from(u16::from_le_bytes([fmt[12], fmt[13]]));
            }
            b"data" => {
                if size != 0 || frame_bytes == 0 || len <= body {
                    return Ok(None);
                }
                let audio = (len - body) / frame_bytes * frame_bytes;
                let riff_size = body + audio - 8;
                if audio == 0 || audio > u64::from(u32::MAX) || riff_size > u64::from(u32::MAX) {
                    return Ok(None);
                }
                return Ok(Some(Patch {
                    riff_size: riff_size as u32,
                    data_size_at: at + 4,
                    data_size: audio as u32,
                }));
            }
            _ => {}
        }
        // Chunks are word aligned: an odd size is followed by one pad byte.
        at = body + size + (size & 1);
    }
    Ok(None)
}

/// A file whose size fields read as [`Patch`] says, and whose bytes are otherwise untouched.
pub(crate) struct PatchedFile {
    file: File,
    len: u64,
    pos: u64,
    fields: [(u64, [u8; 4]); 2],
}

impl PatchedFile {
    pub(crate) fn new(file: File, patch: Patch) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            pos: 0,
            fields: [
                (RIFF_SIZE_AT, patch.riff_size.to_le_bytes()),
                (patch.data_size_at, patch.data_size.to_le_bytes()),
            ],
        })
    }
}

impl Read for PatchedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read(buf)?;
        let start = self.pos;
        let end = start + read as u64;
        for (at, bytes) in &self.fields {
            let from = start.max(*at);
            let to = end.min(*at + 4);
            for offset in from..to {
                buf[(offset - start) as usize] = bytes[(offset - at) as usize];
            }
        }
        self.pos = end;
        Ok(read)
    }
}

impl Seek for PatchedFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.file.seek(to)?;
        Ok(self.pos)
    }
}

impl MediaSource for PatchedFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}
