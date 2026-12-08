//! The file as TagLib's readers see it through Navidrome's stream: a length fixed when the file
//! is opened, reads that stop at the end, seeks clamped to the file, and TagLib's `find` and
//! `rfind` in 1 KB buffers. Every read goes through the caller's handle, so a deadline or a
//! handle error stops the parse at its next read.

use std::io::{self, ErrorKind, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};

use super::bytes;
use crate::read::{PICTURE_EDGE_BYTES, ParseBudget, PictureMark, ReadSeek};

/// Why a parse stopped before it ended.
#[derive(Debug)]
pub(crate) enum Stop {
    /// The handle failed (the share went away, permissions changed).
    Io(io::Error),
    /// The parse deadline passed.
    Deadline,
    /// The extractor was shut down.
    Shutdown,
}

pub(crate) type Res<T> = Result<T, Stop>;

/// TagLib's `File::bufferSize()`.
pub(crate) const BUFFER_SIZE: usize = 1024;

/// The most one read of a block asks the handle for at a time.
const READ_PIECE: usize = 1 << 20;

/// Where a seek is counted from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum From {
    Start,
    Current,
    End,
}

pub(crate) struct Stream<'a> {
    file: &'a mut dyn ReadSeek,
    budget: &'a ParseBudget,
    shutdown: Option<&'a AtomicBool>,
    length: i64,
    position: i64,
    /// Marks of the embedded pictures read so far, in file order.
    marks: Vec<PictureMark>,
}

impl<'a> Stream<'a> {
    pub(crate) fn new(
        file: &'a mut dyn ReadSeek,
        length: u64,
        budget: &'a ParseBudget,
        shutdown: Option<&'a AtomicBool>,
    ) -> Stream<'a> {
        Stream {
            file,
            budget,
            shutdown,
            length: i64::try_from(length).unwrap_or(i64::MAX),
            position: 0,
            marks: Vec::new(),
        }
    }

    /// Stops the parse once its deadline passed or the extractor shut down; loops that do
    /// not read call it once per turn.
    pub(crate) fn step(&self) -> Res<()> {
        if self.budget.expired() {
            return Err(Stop::Deadline);
        }
        if self.shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(Stop::Shutdown);
        }
        Ok(())
    }

    pub(crate) fn length(&self) -> i64 {
        self.length
    }

    pub(crate) fn tell(&self) -> i64 {
        self.position
    }

    /// `seek`: the new position is clamped to the file.
    pub(crate) fn seek(&mut self, offset: i64, from: From) {
        let target = match from {
            From::Start => offset,
            From::Current => self.position.saturating_add(offset),
            From::End => self.length.saturating_add(offset),
        };
        self.position = target.clamp(0, self.length);
    }

    /// Marks the picture held in the `len` bytes from `start` by reading its two ends only; the
    /// position is kept. A range past the end of the file is marked as far as the file goes.
    pub(crate) fn mark_picture(&mut self, start: i64, len: u64) -> Res<()> {
        let back = self.position;
        let edge = len.min(PICTURE_EDGE_BYTES as u64);
        let edge_len = usize::try_from(edge).unwrap_or(PICTURE_EDGE_BYTES);
        self.seek_to(start);
        let head = self.read_block(edge_len)?;
        self.seek_to(start.saturating_add(i64::try_from(len - edge).unwrap_or(i64::MAX)));
        let tail = self.read_block(edge_len)?;
        self.position = back;
        self.marks.push(PictureMark::from_edges(len, &head, &tail));
        Ok(())
    }

    /// Records the mark of a picture whose bytes the reader holds.
    pub(crate) fn push_mark(&mut self, mark: PictureMark) {
        self.marks.push(mark);
    }

    /// Forgets the marks left by a reader that did not open the file.
    pub(crate) fn clear_marks(&mut self) {
        self.marks.clear();
    }

    /// The marks gathered, in file order.
    pub(crate) fn take_marks(&mut self) -> Vec<PictureMark> {
        std::mem::take(&mut self.marks)
    }

    pub(crate) fn seek_to(&mut self, offset: i64) {
        self.seek(offset, From::Start);
    }

    /// `readBlock`: at most `length` bytes from the position, fewer at the end of the file.
    pub(crate) fn read_block(&mut self, length: usize) -> Res<Vec<u8>> {
        self.step()?;
        if length == 0 || self.position >= self.length {
            return Ok(Vec::new());
        }
        let available = u64::try_from(self.length - self.position).unwrap_or(0);
        let wanted = usize::try_from(available.min(length as u64)).unwrap_or(usize::MAX);
        let start = u64::try_from(self.position).unwrap_or(0);
        self.file
            .seek(SeekFrom::Start(start))
            .map_err(|e| self.stop_for(e))?;
        // The block grows as bytes arrive, a piece at a time, so a length a damaged header claims
        // costs memory only for what the file really gives before the deadline.
        let mut block = Vec::with_capacity(wanted.min(READ_PIECE));
        let mut ended = false;
        while block.len() < wanted && !ended {
            if !block.is_empty() {
                self.step()?;
            }
            let start = block.len();
            let end = start + (wanted - start).min(READ_PIECE);
            block.resize(end, 0);
            let mut filled = start;
            while filled < end {
                match self.file.read(&mut block[filled..end]) {
                    Ok(0) => {
                        ended = true;
                        break;
                    }
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(self.stop_for(e)),
                }
            }
            block.truncate(filled);
        }
        self.position += block.len() as i64;
        Ok(block)
    }

    fn stop_for(&self, error: io::Error) -> Stop {
        if self.budget.expired() {
            Stop::Deadline
        } else if self.shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Stop::Shutdown
        } else {
            Stop::Io(error)
        }
    }

    /// TagLib's `File::find`: the first `pattern` at or after `from`, or -1, stopping with -1
    /// once `before` is seen. The position is kept.
    pub(crate) fn find(&mut self, pattern: &[u8], from: i64, before: &[u8]) -> Res<i64> {
        if pattern.len() > BUFFER_SIZE {
            return Ok(-1);
        }
        let size = BUFFER_SIZE as i64;
        let mut buffer_offset = from;
        let mut previous_partial: i64 = -1;
        let mut before_previous_partial: i64 = -1;
        let original = self.tell();
        self.seek_to(from);
        loop {
            let buffer = self.read_block(BUFFER_SIZE)?;
            if buffer.is_empty() {
                break;
            }
            if previous_partial >= 0 && size > previous_partial {
                let pattern_offset = (size - previous_partial) as usize;
                if bytes::contains_at(&buffer, pattern, 0, pattern_offset, usize::MAX) {
                    self.seek_to(original);
                    return Ok(buffer_offset - size + previous_partial);
                }
            }
            if !before.is_empty() && before_previous_partial >= 0 && size > before_previous_partial {
                let before_offset = (size - before_previous_partial) as usize;
                if bytes::contains_at(&buffer, before, 0, before_offset, usize::MAX) {
                    self.seek_to(original);
                    return Ok(-1);
                }
            }
            let location = bytes::find(&buffer, pattern, 0, 1);
            if location >= 0 {
                self.seek_to(original);
                return Ok(buffer_offset + location);
            }
            if !before.is_empty() && bytes::find(&buffer, before, 0, 1) >= 0 {
                self.seek_to(original);
                return Ok(-1);
            }
            previous_partial = bytes::ends_with_partial_match(&buffer, pattern);
            if !before.is_empty() {
                before_previous_partial = bytes::ends_with_partial_match(&buffer, before);
            }
            buffer_offset += size;
        }
        self.seek_to(original);
        Ok(-1)
    }

    /// TagLib's `File::rfind`: the last `pattern` that starts at or before `from` (the end of
    /// the file when `from` is 0), or -1. The position is kept.
    pub(crate) fn rfind(&mut self, pattern: &[u8], from: i64, before: &[u8]) -> Res<i64> {
        if pattern.len() > BUFFER_SIZE {
            return Ok(-1);
        }
        let original = self.tell();
        let from = if from == 0 { self.length() } else { from };
        let mut buffer_length = BUFFER_SIZE as i64;
        let mut buffer_offset = from + pattern.len() as i64;
        loop {
            if buffer_offset > buffer_length {
                buffer_offset -= buffer_length;
            } else {
                buffer_length = buffer_offset;
                buffer_offset = 0;
            }
            self.seek_to(buffer_offset);
            let buffer = self.read_block(usize::try_from(buffer_length).unwrap_or(0))?;
            if buffer.is_empty() {
                break;
            }
            let location = bytes::rfind(&buffer, pattern, 0, 1);
            if location >= 0 {
                self.seek_to(original);
                return Ok(buffer_offset + location);
            }
            if !before.is_empty() && bytes::find(&buffer, before, 0, 1) >= 0 {
                self.seek_to(original);
                return Ok(-1);
            }
        }
        self.seek_to(original);
        Ok(-1)
    }
}
