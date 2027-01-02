//! A file's bytes with unsaved edits. Only the edits are held in memory, so the size of the
//! file doesn't matter.

use std::{
    fs::{self, File},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};

/// How much of the file is read at a time when saving and searching.
const CHUNK: u64 = 1 << 20;

#[derive(Clone, Debug)]
enum Piece {
    /// Bytes still as they are in the file.
    File { start: u64, len: u64 },
    /// Bytes that were typed.
    Added(Arc<[u8]>),
}

impl Piece {
    fn len(&self) -> u64 {
        match self {
            Piece::File { len, .. } => *len,
            Piece::Added(bytes) => bytes.len() as u64,
        }
    }

    /// The part of the piece from `start` to `end`, both from its beginning.
    fn slice(&self, start: u64, end: u64) -> Piece {
        match self {
            Piece::File { start: offset, .. } => Piece::File {
                start: offset + start,
                len: end - start,
            },
            Piece::Added(bytes) => Piece::Added(
                bytes
                    .get(start as usize..end as usize)
                    .unwrap_or_default()
                    .into(),
            ),
        }
    }
}

/// The pieces an edit replaced, to put back.
struct Change {
    offset: u64,
    inserted: u64,
    removed: Vec<Piece>,
    revision: u64,
}

pub struct Buffer {
    path: PathBuf,
    /// The file as it was opened. Saving replaces the path's file but leaves this one, so the
    /// pieces and the undo history stay good.
    file: Arc<File>,
    pieces: Vec<Piece>,
    len: u64,
    undo: Vec<Change>,
    redo: Vec<Change>,
    /// Counts edits; what it was when last saved tells whether there are unsaved changes.
    revision: u64,
    next_revision: u64,
    saved_revision: u64,
}

impl Buffer {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("could not open {path:?}"))?;
        let metadata = file.metadata()?;
        anyhow::ensure!(metadata.is_file(), "{path:?} is not a file");
        let len = metadata.len();
        Ok(Self {
            path: path.to_path_buf(),
            file: Arc::new(file),
            pieces: vec![Piece::File { start: 0, len }],
            len,
            undo: Vec::new(),
            redo: Vec::new(),
            revision: 0,
            next_revision: 1,
            saved_revision: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
    }

    /// Up to `count` bytes from `offset`, fewer at the end of the file.
    pub fn read(&self, offset: u64, count: usize) -> io::Result<Vec<u8>> {
        let end = offset.saturating_add(count as u64).min(self.len);
        let mut bytes = Vec::with_capacity(end.saturating_sub(offset) as usize);
        let mut start = 0;
        for piece in &self.pieces {
            let piece_end = start + piece.len();
            let from = offset.max(start);
            let to = end.min(piece_end);
            if from < to {
                match piece {
                    Piece::File { start: in_file, .. } => {
                        let before = bytes.len();
                        bytes.resize(before + (to - from) as usize, 0);
                        if let Some(target) = bytes.get_mut(before..) {
                            read_exact_at(&self.file, target, in_file + (from - start))?;
                        }
                    }
                    Piece::Added(added) => {
                        let range = (from - start) as usize..(to - start) as usize;
                        bytes.extend_from_slice(added.get(range).unwrap_or_default());
                    }
                }
            }
            start = piece_end;
            if start >= end {
                break;
            }
        }
        Ok(bytes)
    }

    /// Replaces `removed` bytes at `offset` with `bytes`.
    pub fn replace(&mut self, offset: u64, removed: u64, bytes: &[u8]) {
        let offset = offset.min(self.len);
        let removed = removed.min(self.len - offset);
        if removed == 0 && bytes.is_empty() {
            return;
        }
        let inserted = if bytes.is_empty() {
            Vec::new()
        } else {
            vec![Piece::Added(bytes.into())]
        };
        let old = self.splice(offset, removed, inserted);
        self.undo.push(Change {
            offset,
            inserted: bytes.len() as u64,
            removed: old,
            revision: self.revision,
        });
        self.redo.clear();
        self.revision = self.next_revision;
        self.next_revision += 1;
    }

    /// Undoes the last edit, returning where it was.
    pub fn undo(&mut self) -> Option<u64> {
        let change = self.undo.pop()?;
        let reverse = self.apply(change);
        let offset = reverse.offset;
        self.redo.push(reverse);
        Some(offset)
    }

    pub fn redo(&mut self) -> Option<u64> {
        let change = self.redo.pop()?;
        let reverse = self.apply(change);
        let offset = reverse.offset;
        self.undo.push(reverse);
        Some(offset)
    }

    fn apply(&mut self, change: Change) -> Change {
        let inserted = change.removed.iter().map(Piece::len).sum();
        let removed = self.splice(change.offset, change.inserted, change.removed);
        let revision = std::mem::replace(&mut self.revision, change.revision);
        Change {
            offset: change.offset,
            inserted,
            removed,
            revision,
        }
    }

    /// Puts `new` in place of `removed` bytes at `offset`, returning the pieces taken out.
    fn splice(&mut self, offset: u64, removed: u64, new: Vec<Piece>) -> Vec<Piece> {
        let end = offset + removed;
        let added: u64 = new.iter().map(Piece::len).sum();
        let mut before = Vec::new();
        let mut taken = Vec::new();
        let mut after = Vec::new();
        let mut start = 0;
        for piece in self.pieces.drain(..) {
            let len = piece.len();
            let piece_end = start + len;
            if start < offset {
                before.push(piece.slice(0, len.min(offset - start)));
            }
            let from = offset.max(start);
            let to = end.min(piece_end);
            if from < to {
                taken.push(piece.slice(from - start, to - start));
            }
            if piece_end > end {
                after.push(piece.slice(end.saturating_sub(start).min(len), len));
            }
            start = piece_end;
        }
        before.extend(new);
        before.extend(after);
        before.retain(|piece| piece.len() > 0);
        self.pieces = before;
        self.len = self.len - removed + added;
        taken
    }

    /// The offset of the first occurrence of `needle` at or after `from`, wrapping around.
    pub fn find(&self, needle: &[u8], from: u64) -> io::Result<Option<u64>> {
        if needle.is_empty() {
            return Ok(None);
        }
        let from = from.min(self.len);
        let wrapped_end = from.saturating_add(needle.len() as u64 - 1);
        for (start, end) in [(from, self.len), (0, wrapped_end.min(self.len))] {
            let mut position = start;
            while position + needle.len() as u64 <= end {
                let count = (end - position).min(CHUNK + needle.len() as u64) as usize;
                let chunk = self.read(position, count)?;
                if let Some(found) = chunk
                    .windows(needle.len())
                    .position(|window| window == needle)
                {
                    return Ok(Some(position + found as u64));
                }
                position += (chunk.len() + 1 - needle.len()).max(1) as u64;
            }
        }
        Ok(None)
    }

    /// The bytes as they are now, for searching or saving away from the UI thread.
    pub fn snapshot(&self) -> Self {
        Self {
            path: self.path.clone(),
            file: self.file.clone(),
            pieces: self.pieces.clone(),
            len: self.len,
            undo: Vec::new(),
            redo: Vec::new(),
            revision: self.revision,
            next_revision: self.next_revision,
            saved_revision: self.saved_revision,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Records that the bytes of `revision` are what the file now holds.
    pub fn saved(&mut self, revision: u64) {
        self.saved_revision = revision;
    }

    /// Writes the file, through a temporary one beside it so that a failure leaves it whole.
    pub fn write(&self) -> Result<()> {
        // A link is kept: what it points at is what gets written.
        let target = fs::canonicalize(&self.path)?;
        let folder = target.parent().context("the file has no folder")?;
        let mut temporary = tempfile::NamedTempFile::new_in(folder)?;
        let mut offset = 0;
        while offset < self.len {
            let chunk = self.read(offset, CHUNK as usize)?;
            anyhow::ensure!(
                !chunk.is_empty(),
                "the file changed while it was being saved"
            );
            temporary.write_all(&chunk)?;
            offset += chunk.len() as u64;
        }
        temporary
            .as_file()
            .set_permissions(fs::metadata(&target)?.permissions())?;
        temporary.as_file().sync_all()?;
        temporary.persist(&target)?;
        Ok(())
    }
}

/// Reads without moving a cursor, so that snapshots can share the open file.
#[cfg(unix)]
fn read_exact_at(file: &File, target: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, target, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut target: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !target.is_empty() {
        let read = file.seek_read(target, offset)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        target = target.get_mut(read..).unwrap_or_default();
        offset += read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(buffer: &Buffer) -> Vec<u8> {
        buffer.read(0, buffer.len() as usize).unwrap()
    }

    #[test]
    fn test_edit_undo_and_save() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("data.bin");
        fs::write(&path, b"0123456789")?;
        let mut buffer = Buffer::open(&path)?;

        buffer.replace(2, 3, b"ab");
        assert_eq!(all(&buffer), b"01ab56789");
        buffer.replace(0, 0, b">");
        buffer.replace(buffer.len(), 0, b"<");
        assert_eq!(all(&buffer), b">01ab56789<");
        buffer.replace(2, 7, b"");
        assert_eq!(all(&buffer), b">09<");
        assert_eq!(buffer.read(1, 2)?, b"09");

        assert_eq!(buffer.undo(), Some(2));
        assert_eq!(all(&buffer), b">01ab56789<");
        buffer.undo();
        buffer.undo();
        buffer.undo();
        assert_eq!(all(&buffer), b"0123456789");
        assert!(!buffer.is_dirty());
        buffer.redo();
        assert_eq!(all(&buffer), b"01ab56789");
        assert!(buffer.is_dirty());

        buffer.write()?;
        buffer.saved(buffer.revision());
        assert!(!buffer.is_dirty());
        assert_eq!(fs::read(&path)?, b"01ab56789");
        assert_eq!(all(&buffer), b"01ab56789");
        assert_eq!(fs::read_dir(folder.path())?.count(), 1);
        // What was undone before saving can still be brought back afterwards.
        buffer.undo();
        assert_eq!(all(&buffer), b"0123456789");
        assert!(buffer.is_dirty());
        Ok(())
    }

    #[test]
    fn test_find_across_pieces_and_wrapping() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("data.bin");
        let mut contents = vec![0; CHUNK as usize * 2];
        // Across the boundary between two reads.
        contents[CHUNK as usize - 2..CHUNK as usize + 2].copy_from_slice(b"wxyz");
        fs::write(&path, &contents)?;
        let mut buffer = Buffer::open(&path)?;
        assert_eq!(buffer.find(b"wxyz", 0)?, Some(CHUNK - 2));
        assert_eq!(buffer.find(b"wxyz", CHUNK)?, Some(CHUNK - 2));
        assert_eq!(buffer.find(b"nothing", 5)?, None);
        buffer.replace(10, 1, b"q");
        assert_eq!(buffer.find(b"\0q\0", 100)?, Some(9));
        Ok(())
    }

    #[test]
    fn test_large_file_is_not_loaded() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("large.bin");
        let len = 1 << 30;
        File::create(&path)?.set_len(len)?;
        let mut buffer = Buffer::open(&path)?;
        buffer.replace(len - 1, 1, b"z");
        assert_eq!(buffer.read(len - 3, 16)?, [0, 0, b'z']);
        Ok(())
    }
}
