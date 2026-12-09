//! One connection to a peer, after the handshake.
//!
//! The connection's task reads and handles messages; a writer task owns the
//! socket's write half. Control messages and piece data reach the writer
//! through channels it drains on its own, so the reading side never waits on
//! the socket: two peers uploading to each other cannot stall with both
//! waiting to write.
//!
//! Requested blocks that lie next to each other in the torrent are read from
//! storage together, as one run, and written to the socket with one
//! vectored write: a blocking-thread hand-off, a read and a write per run
//! rather than per 16 KiB block.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::io::{AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::sync::{Notify, mpsc};
use tokio_util::codec::{Encoder, FramedRead};

use crate::bitfield::Bitfield;
use crate::ext::{ExtHandshake, METADATA_PIECE, MetadataMsg, UT_METADATA};
use crate::metadata::Early;
use crate::pace::{Pacer, Socket};
use crate::picker::{BlockOutcome, ConnId};
use crate::storage::Storage;
use crate::torrent::{BUFFERED_KIB, Cmd, Event, PeerCounters, State, TorrentShared};
use crate::transport::{Link, PeerAddr, PeerStream};
use crate::window::Window;
use crate::wire::{BLOCK, BlockRef, Codec, Handshake, MAX_BLOCK, Message, PIECE_HEADER, piece_header};

/// Requests we queue for one peer, and advertise as `reqq`.
const MAX_QUEUED: usize = 2048;
/// Most bytes read from storage at once for one peer. Reading 256 KiB costs
/// the same hand-off to a blocking thread and the same system call as
/// reading one 16 KiB block, and copying it takes tens of microseconds.
const READ_RUN: usize = 256 * 1024;
/// Bytes read, or being read, for one peer and not yet written to the
/// socket: a few runs, so the next is read while the last is written, while
/// memory per connection stays bounded and a choke still stops what has not
/// been written.
const UPLOAD_PIPELINE: usize = 4 * READ_RUN;
/// Read buffers kept per torrent for later runs: as many as four
/// connections' pipelines hold, so at most 4 MiB while a torrent is idle.
const KEPT_BUFFERS: usize = 4 * UPLOAD_PIPELINE / READ_RUN;
/// Seconds of the smoothed rate to keep requested. Once the rate is known
/// this fills paths of tens of milliseconds; the measured window (see
/// [`Window`]) raises the queue above it at the start of a connection, where
/// the rate is not yet known, and on round trips too long for it.
const QUEUE_SECONDS: f64 = 3.0;
/// The fewest bytes of requests kept by the rate-based sizing, and all it
/// keeps before a rate is known.
const INITIAL_QUEUE: u64 = 1 << 20;
/// Bytes of requests the measured window keeps beyond its rate × round trip.
const MIN_QUEUE: u64 = 256 * 1024;
/// Bytes of requests that must be due before any are sent, so that they go
/// out in batches.
const REQUEST_BATCH: u64 = 128 * 1024;
/// Round trips shorter than this are not real: a reply that crossed a
/// fresh request for the same block.
const MIN_LATENCY: Duration = Duration::from_micros(100);
/// Requests another connection has held this long are asked for here too.
const STALE_AFTER: Duration = Duration::from_secs(15);
/// Keepalive interval. Short, so NAT and proxy state on the path survives.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// A peer that sends nothing at all for this long, keepalives included, is
/// gone.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// After the peer rejects a request it was expected to serve, wait this long
/// before asking it for more, rather than asking again at once.
const REJECT_PAUSE: Duration = Duration::from_secs(1);

/// One connection's runs, from when their reads start until they are
/// written or dropped.
#[derive(Default)]
struct Pipeline {
    state: Mutex<Pending>,
    /// Signalled as runs leave, so the connection can read more.
    room: Notify,
}

#[derive(Default)]
struct Pending {
    bytes: usize,
    /// How many times each block is in the pipeline, and how many of those,
    /// the oldest, the peer has cancelled: a cancel reaches every copy not
    /// yet written, and a request after it is answered.
    blocks: HashMap<BlockRef, (u32, u32)>,
}

impl Pending {
    fn add(&mut self, b: BlockRef) {
        self.blocks.entry(b).or_insert((0, 0)).0 += 1;
    }

    fn remove(&mut self, b: BlockRef) {
        if let Some(e) = self.blocks.get_mut(&b) {
            e.0 -= 1;
            e.1 = e.1.min(e.0);
            if e.0 == 0 {
                self.blocks.remove(&b);
            }
        }
    }

    fn cancel(&mut self, b: BlockRef) {
        if let Some(e) = self.blocks.get_mut(&b) {
            e.1 = e.0;
        }
    }

    /// Whether the next copy of `b` to be written was cancelled. Copies are
    /// written oldest first, so a cancelled one is skipped once.
    fn take_cancelled(&mut self, b: BlockRef) -> bool {
        match self.blocks.get_mut(&b) {
            Some(e) if e.1 > 0 => {
                e.1 -= 1;
                true
            }
            _ => false,
        }
    }
}

/// Buffers of runs that have been written, for later runs to read into.
/// A new 256 KiB buffer costs page faults and clearing on every run, which
/// took a quarter of a sender's CPU.
#[derive(Default)]
pub(crate) struct ReadBuffers(Mutex<Vec<Vec<u8>>>);

impl ReadBuffers {
    /// A buffer of at least `len` bytes, its contents left over.
    fn take(&self, len: usize) -> Vec<u8> {
        if len > READ_RUN {
            return vec![0; len];
        }
        self.0.lock().unwrap().pop().unwrap_or_else(|| vec![0; READ_RUN])
    }

    fn give(&self, buf: Vec<u8>) {
        let mut kept = self.0.lock().unwrap();
        if buf.len() == READ_RUN && kept.len() < KEPT_BUFFERS {
            kept.push(buf);
        }
    }
}

/// Requested blocks that follow one another in the torrent, read together.
struct Run {
    /// Where the run starts in the torrent.
    at: u64,
    len: usize,
    /// The run in its first `len` bytes.
    data: Vec<u8>,
    /// The blocks to send, and where each starts in `data`.
    blocks: Vec<(BlockRef, usize)>,
    pipeline: Arc<Pipeline>,
    buffers: Arc<ReadBuffers>,
}

impl Run {
    /// Reads the run here if that needs no wait for the disk, and says
    /// whether it did; otherwise [`Run::read`] reads it on a blocking thread.
    fn read_cached(&mut self, storage: &dyn Storage) -> bool {
        self.data = self.buffers.take(self.len);
        storage.read_cached(self.at, &mut self.data[..self.len])
    }

    /// Reads the run, and returns the blocks that could not be read, which
    /// are taken out of it.
    fn read(&mut self, storage: &dyn Storage) -> Vec<(BlockRef, io::Error)> {
        if self.data.len() < self.len {
            self.data = self.buffers.take(self.len);
        }
        if storage.read(self.at, &mut self.data[..self.len]).is_ok() {
            return Vec::new();
        }
        // Block by block, so an error is put down to its own piece and the
        // blocks that can be read are still sent.
        let mut failed = Vec::new();
        let mut i = 0;
        while i < self.blocks.len() {
            let (b, off) = self.blocks[i];
            match storage.read(self.at + off as u64, &mut self.data[off..off + b.len as usize]) {
                Ok(()) => i += 1,
                Err(e) => {
                    self.blocks.remove(i);
                    self.pipeline.state.lock().unwrap().remove(b);
                    failed.push((b, e));
                }
            }
        }
        failed
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let mut p = self.pipeline.state.lock().unwrap();
        p.bytes -= self.len;
        for &(b, _) in &self.blocks {
            p.remove(b);
        }
        drop(p);
        self.buffers.give(std::mem::take(&mut self.data));
        self.pipeline.room.notify_one();
    }
}

type Upload = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "connection closed")
}

fn protocol(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// The torrent already has as many connections to this peer as it wants.
pub(crate) fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "connection not wanted")
}

struct Conn {
    t: Arc<TorrentShared>,
    id: ConnId,
    counters: Arc<PeerCounters>,
    ctrl: mpsc::UnboundedSender<Message>,
    data: mpsc::UnboundedSender<Run>,
    pipeline: Arc<Pipeline>,
    fast: bool,
    am_choking: bool,
    /// `am_choking`, for the writer deciding whether to still send.
    choking: Arc<AtomicBool>,
    am_interested: bool,
    peer_choking: bool,
    got_bitfield: bool,
    /// Requests sent and not yet answered: when each was sent, and whether
    /// its round trip can be timed.
    outstanding: HashMap<BlockRef, (Instant, bool)>,
    /// Requests given up (choked, cancelled) that the peer may still answer.
    /// A block asked for again while in here is not timed, since the reply
    /// may be to the earlier request.
    abandoned: HashSet<BlockRef>,
    uploads_queued: VecDeque<BlockRef>,
    uploads: FuturesUnordered<Upload>,
    peer_ext: ExtHandshake,
    last_progress: Instant,
    /// Under a rate limit, when the connection may next be read.
    read_after: Option<tokio::time::Instant>,
    last_sent: Instant,
    last_received: Instant,
    paused_until: Option<Instant>,
    rate_down: f64,
    rate_up: f64,
    /// Sizes the request queue from the connection's rate and round trip.
    window: Window,
    tick_down: u64,
    up_total: u64,
    scratch: Vec<BlockRef>,
}

/// Runs a connection until it closes. The handshake has been exchanged;
/// `socket` is the TCP socket under `stream`, if there is one, to pace writes
/// to. `handed` is what a metadata fetch left of a connection it handed
/// over. Returns how it ended and the payload bytes it moved either way.
pub(crate) async fn run(
    t: Arc<TorrentShared>,
    stream: PeerStream,
    socket: Option<Socket>,
    theirs: Handshake,
    addr: PeerAddr,
    link: Link,
    handed: Option<Early>,
) -> (io::Result<()>, u64) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let Some((id, counters)) = t.register(addr.clone(), &theirs, link, cmd_tx) else {
        return (Err(refused()), 0);
    };
    let (rd, wr) = tokio::io::split(stream);
    let mut reader = FramedRead::with_capacity(rd, Codec, 256 * 1024);
    let handed_over = handed.is_some();
    let early = match handed {
        Some(h) => {
            reader.read_buffer_mut().extend_from_slice(&h.unread);
            h.messages
        }
        None => Vec::new(),
    };
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let (data_tx, data_rx) = mpsc::unbounded_channel();
    let pipeline = Arc::new(Pipeline::default());
    let choking = Arc::new(AtomicBool::new(true));
    let fast = theirs.supports_fast();
    let mut writer = tokio::spawn(
        Writer {
            wr,
            ctrl: ctrl_rx,
            data: data_rx,
            pipeline: pipeline.clone(),
            choking: choking.clone(),
            fast,
            t: t.clone(),
            counters: counters.clone(),
            pacer: socket.and_then(Pacer::new),
        }
        .run(),
    );

    let now = Instant::now();
    let mut c = Conn {
        t: t.clone(),
        id,
        counters,
        ctrl: ctrl_tx,
        data: data_tx,
        pipeline,
        fast,
        am_choking: true,
        choking,
        am_interested: false,
        peer_choking: true,
        got_bitfield: false,
        outstanding: HashMap::new(),
        abandoned: HashSet::new(),
        uploads_queued: VecDeque::new(),
        uploads: FuturesUnordered::new(),
        peer_ext: ExtHandshake::default(),
        last_progress: now,
        read_after: None,
        last_sent: now,
        last_received: now,
        paused_until: None,
        rate_down: 0.0,
        rate_up: 0.0,
        window: Window::new(),
        tick_down: 0,
        up_total: 0,
        scratch: Vec::new(),
    };

    let result = async {
        c.greet(theirs.supports_extensions(), handed_over)?;
        for msg in early {
            c.on_message(msg).await?;
        }
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let gate = c.read_after;
            tokio::select! {
                _ = t.cancel.cancelled() => return Ok(()),
                w = &mut writer => return w.unwrap_or_else(|e| Err(io::Error::other(e))),
                _ = tokio::time::sleep_until(gate.unwrap_or_else(tokio::time::Instant::now)), if gate.is_some() => {
                    c.read_after = None;
                    // Time spent held back by the limit is not a stall.
                    c.last_progress = Instant::now();
                }
                frame = reader.next(), if gate.is_none() => match frame {
                    Some(msg) => {
                        c.last_received = Instant::now();
                        c.on_message(msg?).await?
                    }
                    None => return Ok(()),
                },
                Some(cmd) = cmd_rx.recv() => c.on_cmd(cmd)?,
                Some(done) = c.uploads.next(), if !c.uploads.is_empty() => done?,
                _ = c.pipeline.room.notified(), if !c.uploads_queued.is_empty() => {}
                _ = tick.tick() => c.on_tick()?,
            }
            c.start_uploads();
            c.fill_requests()?;
        }
    }
    .await;

    writer.abort();
    let error = result.as_ref().err().map(|e: &io::Error| e.to_string());
    t.unregister(id, c.outstanding.keys().copied().collect::<Vec<_>>(), error);
    let moved = c.counters.downloaded.load(Ordering::Relaxed) + c.counters.uploaded.load(Ordering::Relaxed);
    (result, moved)
}

/// Owns the socket's write half.
struct Writer {
    wr: WriteHalf<PeerStream>,
    ctrl: mpsc::UnboundedReceiver<Message>,
    data: mpsc::UnboundedReceiver<Run>,
    pipeline: Arc<Pipeline>,
    choking: Arc<AtomicBool>,
    fast: bool,
    t: Arc<TorrentShared>,
    counters: Arc<PeerCounters>,
    pacer: Option<Pacer>,
}

impl Writer {
    async fn run(mut self) -> io::Result<()> {
        let vectored = self.wr.is_write_vectored();
        let mut buf = BytesMut::new();
        let mut runs: Vec<Run> = Vec::new();
        loop {
            tokio::select! {
                biased;
                m = self.ctrl.recv() => match m {
                    Some(m) => Codec.encode(m, &mut buf)?,
                    None => return Ok(()),
                },
                Some(r) = self.data.recv() => runs.push(r),
            }
            // Whatever else is queued goes in the same write, control first.
            while let Ok(m) = self.ctrl.try_recv() {
                Codec.encode(m, &mut buf)?;
            }
            while let Ok(r) = self.data.try_recv() {
                runs.push(r);
            }
            // Each block to send: its run, and where it starts in the run.
            let mut send: Vec<(usize, usize, BlockRef)> = Vec::new();
            if !runs.is_empty() {
                // Nothing is sent after a choke, and a fast peer is told its
                // requests were dropped.
                let choked = self.choking.load(Ordering::Relaxed);
                let mut p = self.pipeline.state.lock().unwrap();
                for (i, run) in runs.iter().enumerate() {
                    for &(b, off) in &run.blocks {
                        if p.take_cancelled(b) {
                            // A fast peer expects a request to be answered
                            // by its piece or a reject (BEP 6).
                            if self.fast {
                                Codec.encode(Message::Reject(b), &mut buf)?;
                            }
                            continue;
                        }
                        if !choked {
                            send.push((i, off, b));
                        } else if self.fast {
                            Codec.encode(Message::Reject(b), &mut buf)?;
                        }
                    }
                }
            }
            let heads: Vec<[u8; PIECE_HEADER]> = send.iter().map(|&(_, _, b)| piece_header(b)).collect();
            let block = |&(i, off, b): &(usize, usize, BlockRef)| &runs[i].data[off..off + b.len as usize];
            if vectored {
                let mut slices = Vec::with_capacity(1 + 2 * send.len());
                slices.push(IoSlice::new(&buf));
                for (h, s) in heads.iter().zip(&send) {
                    slices.push(IoSlice::new(h));
                    slices.push(IoSlice::new(block(s)));
                }
                match &self.pacer {
                    Some(p) => write_paced(&mut self.wr, p, &mut slices).await?,
                    None => write_all_vectored(&mut self.wr, &mut slices).await?,
                }
            } else {
                for (h, s) in heads.iter().zip(&send) {
                    buf.extend_from_slice(h);
                    buf.extend_from_slice(block(s));
                }
                match &self.pacer {
                    Some(p) => write_paced(&mut self.wr, p, &mut [IoSlice::new(&buf)]).await?,
                    None => self.wr.write_all(&buf).await?,
                }
            }
            self.wr.flush().await?;
            let sent: u64 = send.iter().map(|&(_, _, b)| b.len as u64).sum();
            self.counters.uploaded.fetch_add(sent, Ordering::Relaxed);
            self.t.uploaded.fetch_add(sent, Ordering::Relaxed);
            buf.clear();
            runs.clear();
        }
    }
}

/// Writes `bufs` a part at a time, each no more than fits below the socket's
/// writable threshold (see [`Pacer`]) and no less than one piece message.
async fn write_paced(w: &mut (impl AsyncWrite + Unpin), pacer: &Pacer, mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        let mut room = pacer.room(PIECE_HEADER + BLOCK as usize).await?;
        let n = {
            let mut piece = Vec::with_capacity(bufs.len());
            for b in bufs.iter() {
                if room == 0 {
                    break;
                }
                let take = b.len().min(room);
                piece.push(IoSlice::new(&b[..take]));
                room -= take;
            }
            w.write_vectored(&piece).await?
        };
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        IoSlice::advance_slices(&mut bufs, n);
    }
    Ok(())
}

async fn write_all_vectored(w: &mut (impl AsyncWrite + Unpin), mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        match w.write_vectored(bufs).await? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => IoSlice::advance_slices(&mut bufs, n),
        }
    }
    Ok(())
}

impl Conn {
    fn send(&mut self, m: Message) -> io::Result<()> {
        self.last_sent = Instant::now();
        self.ctrl.send(m).map_err(|_| closed())
    }

    /// Opens the conversation. On a connection `handed` over by a metadata
    /// fetch, which sent its own first message, pieces held are announced
    /// one by one, since a bitfield may only come first.
    fn greet(&mut self, extensions: bool, handed: bool) -> io::Result<()> {
        let have = self.t.state.lock().unwrap().picker.have().clone();
        if handed {
            for p in have.ones() {
                self.send(Message::Have(p))?;
            }
        } else {
            let msg = if self.fast && have.is_full() {
                Message::HaveAll
            } else if self.fast && have.count() == 0 {
                Message::HaveNone
            } else {
                Message::Bitfield(Bytes::copy_from_slice(have.as_bytes()))
            };
            self.send(msg)?;
        }
        if extensions {
            let hs = ExtHandshake {
                ut_metadata: Some(UT_METADATA),
                metadata_size: Some(self.t.info.raw().len() as u64),
                client: Some(self.t.session.client.clone()),
                reqq: Some(MAX_QUEUED as u32),
                listen_port: self.t.session.local_addr.map(|a| a.port()),
            };
            self.send(Message::Extended {
                id: 0,
                payload: hs.encode(),
            })?;
        }
        // A private torrent's peers are known by the info hash (or a pinned
        // certificate), so they are served from the start.
        if self.t.upload && self.t.info.private {
            self.set_choke(false)?;
        }
        Ok(())
    }

    fn set_choke(&mut self, choke: bool) -> io::Result<()> {
        if self.am_choking == choke {
            return Ok(());
        }
        self.am_choking = choke;
        self.choking.store(choke, Ordering::Relaxed);
        if choke {
            // Requests not yet started are dropped; a fast peer is told so.
            for b in std::mem::take(&mut self.uploads_queued) {
                if self.fast {
                    self.send(Message::Reject(b))?;
                }
            }
        }
        {
            let mut s = self.t.state.lock().unwrap();
            if let Some(p) = s.peers.get_mut(&self.id) {
                p.choked = choke;
                if !choke {
                    p.last_unchoked = Some(Instant::now());
                }
            }
        }
        self.send(if choke { Message::Choke } else { Message::Unchoke })
    }

    fn set_interested(&mut self, interested: bool) -> io::Result<()> {
        self.am_interested = interested;
        self.counters.am_interested.store(interested, Ordering::Relaxed);
        self.send(if interested {
            Message::Interested
        } else {
            Message::NotInterested
        })
    }

    fn release_all(&mut self) {
        if self.outstanding.is_empty() {
            return;
        }
        let mut s = self.t.state.lock().unwrap();
        for (b, _) in self.outstanding.drain() {
            s.picker.release(self.id, b);
            self.abandoned.insert(b);
        }
        self.counters.outstanding.store(0, Ordering::Relaxed);
    }

    /// Updates interest after learning what the peer has.
    fn update_interest(&mut self) -> io::Result<()> {
        let wants = {
            let s = self.t.state.lock().unwrap();
            s.peers
                .get(&self.id)
                .map(|p| s.picker.wants_from(&p.bits))
                .unwrap_or(false)
        };
        if wants != self.am_interested {
            self.set_interested(wants)?;
        }
        Ok(())
    }

    fn set_peer_bits(&mut self, bits: Bitfield) -> io::Result<()> {
        if self.got_bitfield {
            return Err(protocol("bitfield sent twice"));
        }
        self.got_bitfield = true;
        let mut s = self.t.state.lock().unwrap();
        s.picker.peer_bitfield(&bits);
        if let Some(p) = s.peers.get_mut(&self.id) {
            p.bits = bits;
        }
        Ok(())
    }

    async fn on_message(&mut self, msg: Message) -> io::Result<()> {
        let n = self.t.info.num_pieces();
        match msg {
            Message::KeepAlive | Message::Suggest(_) | Message::AllowedFast(_) | Message::Port(_) => {}
            Message::Unknown { .. } => {}
            Message::Choke | Message::Unchoke => {
                let choking = matches!(msg, Message::Choke);
                self.peer_choking = choking;
                self.counters.peer_choking.store(choking, Ordering::Relaxed);
                if choking {
                    self.release_all();
                }
            }
            Message::Interested | Message::NotInterested => {
                let interested = matches!(msg, Message::Interested);
                let unchoke_now = {
                    let mut s = self.t.state.lock().unwrap();
                    let unchoked = s.peers.values().filter(|p| !p.choked).count();
                    if let Some(p) = s.peers.get_mut(&self.id) {
                        p.interested = interested;
                    }
                    interested && unchoked < 8 && self.t.upload
                };
                if unchoke_now {
                    self.set_choke(false)?;
                }
            }
            Message::Have(p) => {
                if p >= n {
                    return Err(protocol(format!("have for piece {p} of {n}")));
                }
                {
                    let mut s = self.t.state.lock().unwrap();
                    let fresh = s.peers.get_mut(&self.id).is_some_and(|e| e.bits.set(p));
                    if fresh {
                        s.picker.peer_has(p);
                    }
                }
                self.got_bitfield = true;
                if !self.am_interested {
                    self.update_interest()?;
                }
            }
            Message::Bitfield(b) => {
                let bits = Bitfield::from_bytes(&b, n).ok_or_else(|| protocol("bitfield of the wrong length"))?;
                self.set_peer_bits(bits)?;
                self.update_interest()?;
            }
            Message::HaveAll => {
                self.set_peer_bits(Bitfield::full(n))?;
                self.update_interest()?;
            }
            Message::HaveNone => {
                self.set_peer_bits(Bitfield::new(n))?;
            }
            Message::Request(b) => self.on_request(b)?,
            Message::Cancel(b) => {
                let queued = self.uploads_queued.len();
                self.uploads_queued.retain(|q| *q != b);
                if self.fast {
                    for _ in self.uploads_queued.len()..queued {
                        self.send(Message::Reject(b))?;
                    }
                }
                self.pipeline.state.lock().unwrap().cancel(b);
            }
            Message::Reject(b) => {
                if self.outstanding.remove(&b).is_some() {
                    self.t.state.lock().unwrap().picker.release(self.id, b);
                    self.counters
                        .outstanding
                        .store(self.outstanding.len() as u64, Ordering::Relaxed);
                    if !self.peer_choking {
                        self.paused_until = Some(Instant::now() + REJECT_PAUSE);
                    }
                }
            }
            Message::Piece { piece, offset, data } => self.on_piece(piece, offset, data).await?,
            Message::Extended { id, payload } => self.on_extended(id, payload)?,
        }
        Ok(())
    }

    fn on_request(&mut self, b: BlockRef) -> io::Result<()> {
        let valid = b.piece < self.t.info.num_pieces()
            && b.len > 0
            && b.len <= MAX_BLOCK
            && (b.offset as u64 + b.len as u64) <= self.t.info.piece_size(b.piece);
        if !valid {
            return Err(protocol(format!("bad request {b:?}")));
        }
        let have = self.t.state.lock().unwrap().picker.have().get(b.piece);
        if self.am_choking || !have || !self.t.upload || self.uploads_queued.len() >= MAX_QUEUED {
            if self.fast {
                self.send(Message::Reject(b))?;
            }
            return Ok(());
        }
        self.uploads_queued.push_back(b);
        Ok(())
    }

    /// Starts reading queued requests, as runs of blocks that follow one
    /// another, while the pipeline has room.
    fn start_uploads(&mut self) {
        // Under a rate limit a run is no more than the limit lets through at
        // once, so reading blocks together does not make bursts bigger.
        let most = self
            .t
            .limit
            .as_ref()
            .map_or(READ_RUN, |l| (l.burst() as usize).min(READ_RUN));
        let piece_length = self.t.info.piece_length;
        let at = |b: BlockRef| b.piece as u64 * piece_length + b.offset as u64;
        while let Some(&first) = self.uploads_queued.front() {
            let mut p = self.pipeline.state.lock().unwrap();
            if p.bytes + most > UPLOAD_PIPELINE {
                return;
            }
            let mut run = Run {
                at: at(first),
                len: 0,
                data: Vec::new(),
                blocks: Vec::new(),
                pipeline: self.pipeline.clone(),
                buffers: self.t.read_buffers.clone(),
            };
            while let Some(&b) = self.uploads_queued.front() {
                if at(b) != run.at + run.len as u64 || (run.len > 0 && run.len + b.len as usize > most) {
                    break;
                }
                self.uploads_queued.pop_front();
                p.add(b);
                run.blocks.push((b, run.len));
                run.len += b.len as usize;
            }
            p.bytes += run.len;
            drop(p);

            let t = self.t.clone();
            let ctrl = self.ctrl.clone();
            let data = self.data.clone();
            let choking = self.choking.clone();
            let fast = self.fast;
            self.uploads.push(Box::pin(async move {
                let (run, failed) = {
                    let _permit = t.disk.clone().acquire_owned().await.map_err(|_| closed())?;
                    let storage = t.storage.clone();
                    // From memory a run is read here, saving the two thread
                    // wake-ups of a hand-off; from the disk, on a thread
                    // that may block.
                    if run.read_cached(&*storage) {
                        (run, Vec::new())
                    } else {
                        tokio::task::spawn_blocking(move || {
                            let failed = run.read(&*storage);
                            (run, failed)
                        })
                        .await
                        .map_err(io::Error::other)?
                    }
                };
                for (b, e) in failed {
                    t.emit(Event::StorageError {
                        piece: b.piece,
                        kind: e.kind(),
                        error: e.to_string(),
                    });
                    if fast {
                        let _ = ctrl.send(Message::Reject(b));
                    }
                }
                if let Some(l) = &t.limit
                    && !choking.load(Ordering::Relaxed)
                {
                    l.take(run.blocks.iter().map(|(b, _)| b.len as u64).sum()).await;
                }
                data.send(run).map_err(|_| closed())
            }));
        }
    }

    async fn on_piece(&mut self, piece: u32, offset: u32, data: Bytes) -> io::Result<()> {
        let b = BlockRef {
            piece,
            offset,
            len: data.len() as u32,
        };
        let len = data.len() as u64;
        // Over the limit, the connection is not read again until the debt
        // is paid, so TCP slows the sender down rather than data piling up;
        // everything else the connection does carries on meanwhile.
        if let Some(l) = &self.t.limit {
            let wait = l.reserve(len);
            if !wait.is_zero() {
                self.read_after = Some(tokio::time::Instant::now() + wait);
            }
        }
        let now = Instant::now();
        if let Some((asked, timed)) = self.outstanding.remove(&b) {
            let latency = now.duration_since(asked);
            if timed && latency >= MIN_LATENCY {
                self.window.latency(latency);
            }
        }
        self.abandoned.remove(&b);
        self.counters
            .outstanding
            .store(self.outstanding.len() as u64, Ordering::Relaxed);
        self.last_progress = now;
        self.tick_down += len;
        self.counters.downloaded.fetch_add(len, Ordering::Relaxed);

        let outcome = self.t.state.lock().unwrap().picker.on_block(self.id, b, data);
        match outcome {
            BlockOutcome::Accepted { cancel, piece: done } => {
                self.window.delivered(now, len);
                self.t.downloaded.fetch_add(len, Ordering::Relaxed);
                if let Some(other) = cancel
                    && let Some(p) = self.t.state.lock().unwrap().peers.get(&other)
                {
                    let _ = p.tx.send(Cmd::Cancel(b));
                }
                if let Some(blocks) = done {
                    // Waiting here for room holds back reading from this
                    // peer, which is the backpressure a slow disk needs.
                    let kib = (self.t.info.piece_size(piece).div_ceil(1024) as u32).min(BUFFERED_KIB);
                    let permit = self
                        .t
                        .buffered
                        .clone()
                        .acquire_many_owned(kib)
                        .await
                        .map_err(|_| closed())?;
                    self.t.piece_received(piece, blocks, permit);
                }
            }
            BlockOutcome::Duplicate | BlockOutcome::Unexpected => {
                self.t.wasted.fetch_add(len, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn on_extended(&mut self, id: u8, payload: Bytes) -> io::Result<()> {
        if id == 0 {
            if let Some(hs) = ExtHandshake::parse(&payload) {
                if let Some(client) = &hs.client {
                    let mut s = self.t.state.lock().unwrap();
                    if let Some(p) = s.peers.get_mut(&self.id) {
                        p.client = Some(client.clone());
                    }
                }
                self.peer_ext = hs;
            }
            return Ok(());
        }
        if id != UT_METADATA {
            return Ok(());
        }
        let Some(their_id) = self.peer_ext.ut_metadata else {
            return Ok(());
        };
        if let Some(MetadataMsg::Request(piece)) = MetadataMsg::parse(&payload) {
            let raw = self.t.info.raw();
            let start = piece as usize * METADATA_PIECE;
            let reply = if start < raw.len() {
                MetadataMsg::Data {
                    piece,
                    total: raw.len() as u64,
                    data: Bytes::copy_from_slice(&raw[start..(start + METADATA_PIECE).min(raw.len())]),
                }
            } else {
                MetadataMsg::Reject(piece)
            };
            self.send(Message::Extended {
                id: their_id,
                payload: reply.encode(),
            })?;
        }
        Ok(())
    }

    fn on_cmd(&mut self, cmd: Cmd) -> io::Result<()> {
        match cmd {
            Cmd::Have(p) => self.send(Message::Have(p))?,
            Cmd::Cancel(b) => {
                if self.outstanding.remove(&b).is_some() {
                    self.abandoned.insert(b);
                    self.counters
                        .outstanding
                        .store(self.outstanding.len() as u64, Ordering::Relaxed);
                    self.send(Message::Cancel(b))?;
                }
            }
            Cmd::Choke(choke) => self.set_choke(choke)?,
            Cmd::Fill => self.fill_requests()?,
            Cmd::NotInterested => {
                if self.am_interested {
                    self.set_interested(false)?;
                }
            }
        }
        Ok(())
    }

    fn on_tick(&mut self) -> io::Result<()> {
        let now = Instant::now();
        let up_total = self.counters.uploaded.load(Ordering::Relaxed);
        self.rate_down += (self.tick_down as f64 - self.rate_down) * 0.3;
        self.rate_up += ((up_total - self.up_total) as f64 - self.rate_up) * 0.3;
        self.tick_down = 0;
        self.up_total = up_total;
        self.counters.rate_down.store(self.rate_down as u64, Ordering::Relaxed);
        self.counters.rate_up.store(self.rate_up as u64, Ordering::Relaxed);

        if self.outstanding.is_empty() {
            self.last_progress = now;
        } else if now.duration_since(self.last_progress) > self.t.stall_timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "no data for {}s with {} requests outstanding",
                    self.t.stall_timeout.as_secs(),
                    self.outstanding.len()
                ),
            ));
        }
        if now.duration_since(self.last_received) > IDLE_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("peer silent for {}s", IDLE_TIMEOUT.as_secs()),
            ));
        }
        if now.duration_since(self.last_sent) >= KEEPALIVE {
            self.send(Message::KeepAlive)?;
        }
        Ok(())
    }

    /// Requests to keep outstanding: seconds of the smoothed rate, or the
    /// measured rate × round trip with headroom if that is more, within what
    /// the peer said it queues.
    fn queue_target(&self, now: Instant) -> usize {
        let peer_max = self.peer_ext.reqq.map_or(250, |r| r as usize).clamp(1, MAX_QUEUED);
        let block = self.t.block as u64;
        let fixed = ((self.rate_down * QUEUE_SECONDS) as u64).max(INITIAL_QUEUE);
        let measured = self.window.target(now, MIN_QUEUE, peer_max as u64 * block);
        ((fixed.max(measured) / block) as usize).min(peer_max)
    }

    fn fill_requests(&mut self) -> io::Result<()> {
        if self.peer_choking || !self.am_interested {
            return Ok(());
        }
        let now = Instant::now();
        if self.paused_until.is_some_and(|u| now < u) {
            return Ok(());
        }
        self.paused_until = None;
        let want = self.queue_target(now).saturating_sub(self.outstanding.len());
        if (want as u64 * self.t.block as u64) < REQUEST_BATCH && !self.outstanding.is_empty() {
            return Ok(());
        }
        let mut picked = std::mem::take(&mut self.scratch);
        picked.clear();
        {
            let mut s = self.t.state.lock().unwrap();
            let State { picker, peers, .. } = &mut *s;
            let Some(p) = peers.get(&self.id) else {
                self.scratch = picked;
                return Ok(());
            };
            picker.pick(self.id, &p.bits, want, now, STALE_AFTER, &mut picked);
        }
        if !picked.is_empty() {
            self.window.requested(now, self.outstanding.is_empty());
        }
        // Blocks abandoned long ago and never asked for here again need not
        // be remembered for ever.
        if self.abandoned.len() > 2 * MAX_QUEUED {
            self.abandoned.clear();
        }
        for &b in &picked {
            let timed = !self.abandoned.remove(&b);
            self.outstanding.insert(b, (now, timed));
            self.send(Message::Request(b))?;
        }
        self.counters
            .outstanding
            .store(self.outstanding.len() as u64, Ordering::Relaxed);
        if picked.is_empty() && self.outstanding.is_empty() && self.t.is_complete() && self.am_interested {
            self.set_interested(false)?;
        }
        self.scratch = picked;
        Ok(())
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;

    #[test]
    fn a_cancel_skips_the_copies_before_it_and_not_a_request_after() {
        let b = BlockRef {
            piece: 3,
            offset: 0,
            len: BLOCK,
        };
        let mut p = Pending::default();
        p.add(b);
        p.add(b);
        p.cancel(b);
        p.add(b);
        assert!(p.take_cancelled(b));
        assert!(p.take_cancelled(b));
        assert!(!p.take_cancelled(b), "the request after the cancel is sent");
        for _ in 0..3 {
            p.remove(b);
        }
        assert!(p.blocks.is_empty());

        // A copy that failed to read leaves no cancel behind for a later one.
        p.add(b);
        p.cancel(b);
        p.remove(b);
        p.add(b);
        assert!(!p.take_cancelled(b));
    }
}
