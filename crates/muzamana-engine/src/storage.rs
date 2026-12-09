//! Where a torrent's bytes live.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use bytes::Bytes;
use muzamana_backend::{Backend, HandleCache, ReadAt, RelPath, WriteAt};
use muzamana_torrent::Info;

/// Positioned access to a torrent's concatenated bytes. Called from blocking
/// threads, several at once.
pub trait Storage: Send + Sync + 'static {
    /// Fills `buf` from torrent offset `offset`. Padding reads as zeros.
    fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Writes `data` at torrent offset `offset`. Padding is discarded.
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Writes `blocks`, one after another, at torrent offset `offset`.
    fn write_blocks(&self, offset: u64, blocks: &[Bytes]) -> io::Result<()> {
        let mut offset = offset;
        for b in blocks {
            self.write(offset, b)?;
            offset += b.len() as u64;
        }
        Ok(())
    }
}

/// Hashes piece `piece` as it currently is in `storage`.
pub fn hash_piece(storage: &dyn Storage, info: &Info, piece: u32) -> io::Result<[u8; 20]> {
    let range = info.piece_range(piece);
    let mut buf = vec![0u8; (range.end - range.start) as usize];
    storage.read(range.start, &mut buf)?;
    Ok(muzamana_torrent::sha1(&buf))
}

/// A torrent's files on a [`Backend`], one path per file. Padding files and
/// files given no path are never touched.
pub struct FileStorage {
    info: Arc<Info>,
    backend: Arc<dyn Backend>,
    paths: RwLock<Vec<Option<RelPath>>>,
    writable: bool,
    sized: Vec<AtomicBool>,
    readers: HandleCache<dyn ReadAt>,
    writers: HandleCache<dyn WriteAt>,
    /// Taken around writes, file `i` under lock `i % WRITE_LOCKS`.
    write_locks: Vec<Mutex<()>>,
}

/// Open files kept per storage. Enough for many connections streaming
/// different files, few enough to stay clear of descriptor limits.
const OPEN_FILES: usize = 64;
/// Writes to one file are made one at a time. The kernel holds a file's
/// inode lock through a buffered write anyway, and threads waiting there
/// spin while the holder copies; waiting here, they sleep. Files sharing a
/// lock only rarely write at once.
const WRITE_LOCKS: usize = 64;

impl FileStorage {
    /// `paths[i]` is where `info.files[i]` lives; padding entries are ignored.
    /// A writable storage creates files at their final length on first write.
    pub fn new(info: Arc<Info>, backend: Arc<dyn Backend>, paths: Vec<Option<RelPath>>, writable: bool) -> FileStorage {
        assert_eq!(paths.len(), info.files.len(), "one path per file");
        let paths = paths
            .into_iter()
            .zip(info.files.iter())
            .map(|(p, f)| if f.attr.pad { None } else { p })
            .collect();
        FileStorage {
            sized: (0..info.files.len()).map(|_| AtomicBool::new(false)).collect(),
            info,
            backend,
            paths: RwLock::new(paths),
            writable,
            readers: HandleCache::new(OPEN_FILES),
            writers: HandleCache::new(OPEN_FILES),
            write_locks: (0..WRITE_LOCKS).map(|_| Mutex::new(())).collect(),
        }
    }

    fn write_lock(&self, file: usize) -> MutexGuard<'_, ()> {
        self.write_locks[file % WRITE_LOCKS]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Points file `file` somewhere else, as after renaming it into place.
    pub fn set_path(&self, file: usize, path: Option<RelPath>) {
        self.readers.evict(file);
        self.writers.evict(file);
        self.paths.write().unwrap()[file] = path;
    }

    pub fn path(&self, file: usize) -> Option<RelPath> {
        self.paths.read().unwrap()[file].clone()
    }

    /// Closes every open handle, so files can be renamed or removed.
    pub fn close_all(&self) {
        self.readers.clear();
        self.writers.clear();
    }

    pub fn close(&self, file: usize) {
        self.readers.evict(file);
        self.writers.evict(file);
    }

    fn writer(&self, file: usize) -> io::Result<Option<Arc<dyn WriteAt>>> {
        let Some(path) = self.path(file) else {
            return Ok(None);
        };
        let len = self.info.files[file].length;
        let h = self.writers.get_or_open(file, || {
            let h: Arc<dyn WriteAt> = Arc::from(self.backend.open_write(&path)?);
            if !self.sized[file].swap(true, Ordering::AcqRel) {
                h.set_len(len)?;
            }
            Ok(h)
        })?;
        Ok(Some(h))
    }

    fn reader(&self, file: usize) -> io::Result<Option<Arc<dyn ReadAt>>> {
        if self.writable {
            return Ok(self.writer(file)?.map(|w| {
                let r: Arc<dyn ReadAt> = Arc::new(WriterAsReader(w));
                r
            }));
        }
        let Some(path) = self.path(file) else {
            return Ok(None);
        };
        Ok(Some(
            self.readers
                .get_or_open(file, || Ok(Arc::from(self.backend.open_read(&path)?)))?,
        ))
    }
}

struct WriterAsReader(Arc<dyn WriteAt>);

impl ReadAt for WriterAsReader {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.0.read_at(buf, offset)
    }
}

impl Storage for FileStorage {
    fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        for span in self.info.spans(offset, buf.len() as u64) {
            let dst = &mut buf[span.buf_offset as usize..(span.buf_offset + span.len) as usize];
            match self.reader(span.file)? {
                Some(r) => r.read_exact_at(dst, span.file_offset).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!(
                            "reading {}: {e}",
                            self.path(span.file).map(|p| p.to_string()).unwrap_or_default()
                        ),
                    )
                })?,
                None => dst.fill(0),
            }
        }
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.write_parts(offset, &[data])
    }

    fn write_blocks(&self, offset: u64, blocks: &[Bytes]) -> io::Result<()> {
        let parts: Vec<&[u8]> = blocks.iter().map(|b| &b[..]).collect();
        self.write_parts(offset, &parts)
    }
}

impl FileStorage {
    /// Writes `blocks`, one after another, at torrent offset `offset`, each
    /// file's share in one call.
    fn write_parts(&self, offset: u64, blocks: &[&[u8]]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "storage is read-only"));
        }
        let len = blocks.iter().map(|b| b.len() as u64).sum();
        let mut parts: Vec<&[u8]> = Vec::with_capacity(blocks.len() + 1);
        for span in self.info.spans(offset, len) {
            let Some(w) = self.writer(span.file)? else {
                continue;
            };
            // The parts of the blocks that fall in this span.
            let (from, to) = (span.buf_offset, span.buf_offset + span.len);
            parts.clear();
            let mut at = 0u64;
            for b in blocks {
                let end = at + b.len() as u64;
                if end > from && at < to {
                    parts.push(&b[(from.max(at) - at) as usize..(to.min(end) - at) as usize]);
                }
                at = end;
            }
            let _held = self.write_lock(span.file);
            w.write_all_vectored_at(&parts, span.file_offset)?;
        }
        Ok(())
    }
}

/// A torrent held in memory, for tests.
pub struct MemStorage(pub RwLock<Vec<u8>>);

impl MemStorage {
    pub fn new(data: Vec<u8>) -> MemStorage {
        MemStorage(RwLock::new(data))
    }
}

impl Storage for MemStorage {
    fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let d = self.0.read().unwrap();
        let s = offset as usize;
        buf.copy_from_slice(d.get(s..s + buf.len()).ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut d = self.0.write().unwrap();
        let s = offset as usize;
        d.get_mut(s..s + data.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?
            .copy_from_slice(data);
        Ok(())
    }
}
