//! Which blocks to ask which connection for.
//!
//! Pieces in progress are finished before new ones start, so partly written
//! pieces stay few. New pieces come in index order ([`Order::Sequential`],
//! for private transfers, so files complete and can be moved into place
//! early) or rarest first (for swarms). A block can be requested from two
//! connections at once, but only near the end, or when the first request has
//! gone unanswered for long enough that the connection looks stuck.
//!
//! A piece's blocks are held here as they arrive and handed over together
//! once the last one is in, so the piece can be checked and written whole.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use muzamana_torrent::Info;
use rand::RngExt;

use crate::bitfield::Bitfield;
use crate::wire::{BLOCK, BlockRef};

pub type ConnId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Sequential,
    RarestFirst,
}

#[derive(Debug, Clone, Copy)]
enum Block {
    Free,
    Requested {
        first: ConnId,
        second: Option<ConnId>,
        at: Instant,
    },
    Received,
}

#[derive(Debug)]
struct Partial {
    blocks: Vec<Block>,
    received: u32,
    /// Bytes from the piece's start that travel: up to the end of the
    /// standard block holding the last byte before its trailing padding.
    /// A larger block stops there too, so no more padding travels in it.
    end: u32,
    /// Leading blocks that hold data; the rest are all padding.
    payload_blocks: u32,
    /// Each block's data once received; empty until then, and for padding.
    data: Vec<Bytes>,
    contributors: Vec<ConnId>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BlockOutcome {
    /// Keep it. `cancel` also requested it and should be told not to send.
    /// `piece` holds the piece's blocks, in order, when this one completed
    /// it; trailing padding blocks are empty.
    Accepted {
        cancel: Option<ConnId>,
        piece: Option<Vec<Bytes>>,
    },
    /// Already have this block.
    Duplicate,
    /// Not a block of a piece in progress, or the wrong size.
    Unexpected,
}

/// Most bytes of pieces in progress across every connection. Their blocks
/// are held in memory until the piece is complete, so without a bound a
/// swarm of many peers and large pieces could hold gigabytes. A path of
/// 1 Gbit/s and 500 ms round trips has about this much in flight.
const MAX_IN_PROGRESS: u64 = 64 << 20;

pub struct Picker {
    info: Arc<Info>,
    have: Bitfield,
    /// Pieces given up on: never requested, and not needed for completion.
    unwanted: Bitfield,
    partial: BTreeMap<u32, Partial>,
    availability: Vec<u16>,
    order: Order,
    /// Bytes in each block but a piece's last.
    block: u32,
    /// Bytes of the pieces in progress, whose blocks are held in memory
    /// until each is complete.
    in_progress: u64,
    cursor: u32,
    /// Wanted pieces neither had nor in progress.
    unstarted: u32,
    /// Wanted pieces not yet had.
    missing: u32,
}

impl Picker {
    /// A picker for `info` that asks for blocks of `block` bytes.
    pub fn new(info: Arc<Info>, have: Bitfield, order: Order, block: u32) -> Picker {
        let n = info.num_pieces();
        Picker {
            unstarted: n - have.count(),
            missing: n - have.count(),
            availability: vec![0; n as usize],
            unwanted: Bitfield::new(n),
            info,
            have,
            partial: BTreeMap::new(),
            order,
            block,
            in_progress: 0,
            cursor: 0,
        }
    }

    pub fn have(&self) -> &Bitfield {
        &self.have
    }

    /// Whether every piece still wanted has been verified.
    pub fn is_complete(&self) -> bool {
        self.missing == 0
    }

    fn wanted(&self, piece: u32) -> bool {
        !self.have.get(piece) && !self.unwanted.get(piece)
    }

    /// Stops asking for `piece`. Work in progress on it is dropped; blocks
    /// still in flight arrive as unexpected.
    pub fn unwant(&mut self, piece: u32) {
        if piece >= self.info.num_pieces() || !self.wanted(piece) {
            return;
        }
        self.unwanted.set(piece);
        self.missing -= 1;
        match self.partial.remove(&piece) {
            Some(_) => self.in_progress -= self.info.piece_size(piece),
            None => self.unstarted -= 1,
        }
    }

    pub fn partial_count(&self) -> usize {
        self.partial.len()
    }

    /// Pieces in progress, with the bytes of each received so far.
    pub fn received(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.partial.iter().map(|(&piece, p)| {
            let bytes = (p.received as u64 * self.block as u64).min(self.info.piece_size(piece));
            (piece, bytes)
        })
    }

    fn blocks_in(&self, piece: u32) -> u32 {
        (self.info.piece_size(piece) as u32).div_ceil(self.block)
    }

    /// Bytes of `piece` that travel: see [`Partial::end`].
    fn travels(&self, piece: u32) -> u32 {
        let range = self.info.piece_range(piece);
        let mut payload_end = 0u64;
        for span in self.info.spans(range.start, range.end - range.start) {
            if !self.info.files[span.file].attr.pad {
                payload_end = span.buf_offset + span.len;
            }
        }
        payload_end.next_multiple_of(BLOCK as u64).min(range.end - range.start) as u32
    }

    pub fn peer_has(&mut self, piece: u32) {
        if let Some(a) = self.availability.get_mut(piece as usize) {
            *a = a.saturating_add(1);
        }
    }

    pub fn peer_bitfield(&mut self, bits: &Bitfield) {
        for p in bits.ones() {
            self.peer_has(p);
        }
    }

    pub fn peer_gone(&mut self, bits: &Bitfield) {
        for p in bits.ones() {
            if let Some(a) = self.availability.get_mut(p as usize) {
                *a = a.saturating_sub(1);
            }
        }
    }

    /// Whether `bits` holds a piece we lack and want.
    pub fn wants_from(&self, bits: &Bitfield) -> bool {
        if self.is_complete() {
            return false;
        }
        if bits.is_full() && self.unwanted.count() == 0 {
            return true;
        }
        bits.ones().any(|p| self.wanted(p))
    }

    /// Picks up to `max` blocks for connection `conn`, whose peer has
    /// `peer`. A block requested elsewhere is requested again once it is
    /// `stale_after` old, or near the end of the torrent.
    pub fn pick(
        &mut self,
        conn: ConnId,
        peer: &Bitfield,
        max: usize,
        now: Instant,
        stale_after: Duration,
        out: &mut Vec<BlockRef>,
    ) {
        let start = out.len();
        let full = |out: &Vec<BlockRef>| out.len() - start >= max;

        for (&piece, p) in self.partial.iter_mut() {
            if full(out) {
                return;
            }
            if !peer.get(piece) {
                continue;
            }
            take_free(piece, p, conn, now, max - (out.len() - start), out, self.block);
        }

        // Received blocks stay in memory until their piece is complete, so a
        // new piece is started only while those in progress fit the bound.
        // One is always allowed, whatever its size.
        while !full(out) && (self.partial.is_empty() || self.in_progress < MAX_IN_PROGRESS) {
            let Some(piece) = self.next_new(peer) else { break };
            let end = self.travels(piece);
            let payload_blocks = end.div_ceil(self.block);
            let n = self.blocks_in(piece);
            let mut blocks = vec![Block::Free; n as usize];
            for b in &mut blocks[payload_blocks as usize..] {
                *b = Block::Received;
            }
            let mut p = Partial {
                blocks,
                received: n - payload_blocks,
                end,
                payload_blocks,
                data: vec![Bytes::new(); n as usize],
                contributors: Vec::new(),
            };
            self.unstarted -= 1;
            take_free(piece, &mut p, conn, now, max - (out.len() - start), out, self.block);
            self.partial.insert(piece, p);
            self.in_progress += self.info.piece_size(piece);
        }

        if full(out) {
            return;
        }
        // Blocks another connection holds. In the endgame, the most recently
        // requested first: they sit furthest back in that connection's queue
        // at the peer, so asking again here is the likeliest to win, and the
        // cancel that follows still reaches the first request before it is
        // served. Otherwise only blocks held long enough to look stuck.
        let endgame = self.unstarted == 0;
        let mut held: Vec<(Instant, u32, u32)> = Vec::new();
        for (&piece, p) in &self.partial {
            if !peer.get(piece) {
                continue;
            }
            for (i, b) in p.blocks.iter().enumerate() {
                if let Block::Requested {
                    first,
                    second: None,
                    at,
                } = *b
                    && first != conn
                    && (endgame || now.duration_since(at) >= stale_after)
                {
                    held.push((at, piece, i as u32));
                }
            }
        }
        if endgame {
            held.sort_by_key(|h| std::cmp::Reverse(h.0));
        } else {
            held.sort_by_key(|h| h.0);
        }
        for (_, piece, i) in held.into_iter().take(max - (out.len() - start)) {
            if let Some(p) = self.partial.get_mut(&piece)
                && let Block::Requested { second, .. } = &mut p.blocks[i as usize]
            {
                *second = Some(conn);
                out.push(block_ref(piece, i, self.block, p.end));
            }
        }
    }

    fn next_new(&mut self, peer: &Bitfield) -> Option<u32> {
        if self.unstarted == 0 {
            return None;
        }
        let n = self.info.num_pieces();
        let fresh = |p: u32, s: &Picker| s.wanted(p) && !s.partial.contains_key(&p);
        match self.order {
            Order::Sequential => {
                while self.cursor < n && !fresh(self.cursor, self) {
                    self.cursor += 1;
                }
                (self.cursor..n).find(|&p| peer.get(p) && fresh(p, self))
            }
            Order::RarestFirst => {
                let offset = rand::rng().random_range(0..n);
                let mut best: Option<(u16, u32)> = None;
                for k in 0..n {
                    let p = (offset + k) % n;
                    if !peer.get(p) || !fresh(p, self) {
                        continue;
                    }
                    let a = self.availability[p as usize];
                    if best.is_none_or(|(b, _)| a < b) {
                        best = Some((a, p));
                        if a <= 1 {
                            break;
                        }
                    }
                }
                best.map(|(_, p)| p)
            }
        }
    }

    /// Records block `b` arriving from `conn` with `data`.
    pub fn on_block(&mut self, conn: ConnId, b: BlockRef, data: Bytes) -> BlockOutcome {
        if self.have.get(b.piece) {
            return BlockOutcome::Duplicate;
        }
        let Some(p) = self.partial.get_mut(&b.piece) else {
            return BlockOutcome::Unexpected;
        };
        if !b.offset.is_multiple_of(self.block) || b.offset >= p.end || b.len != (p.end - b.offset).min(self.block) {
            return BlockOutcome::Unexpected;
        }
        let idx = (b.offset / self.block) as usize;
        let cancel = match p.blocks[idx] {
            Block::Received => return BlockOutcome::Duplicate,
            Block::Free => None,
            Block::Requested { first, second, .. } => [Some(first), second].into_iter().flatten().find(|&c| c != conn),
        };
        p.blocks[idx] = Block::Received;
        p.data[idx] = data;
        p.received += 1;
        if !p.contributors.contains(&conn) {
            p.contributors.push(conn);
        }
        let piece = (p.received as usize == p.blocks.len()).then(|| std::mem::take(&mut p.data));
        BlockOutcome::Accepted { cancel, piece }
    }

    /// Fetches `piece` again from the start, as after it could not be
    /// written.
    pub fn restart(&mut self, piece: u32) {
        self.on_verified(piece, false);
    }

    /// Records a hash check. On failure the piece starts over and the
    /// connections that sent it are returned.
    pub fn on_verified(&mut self, piece: u32, ok: bool) -> Vec<ConnId> {
        if ok {
            if self.partial.remove(&piece).is_some() {
                self.in_progress -= self.info.piece_size(piece);
                if !self.unwanted.get(piece) {
                    self.missing -= 1;
                }
            }
            self.have.set(piece);
            return Vec::new();
        }
        let Some(p) = self.partial.get_mut(&piece) else {
            return Vec::new();
        };
        for b in &mut p.blocks[..p.payload_blocks as usize] {
            *b = Block::Free;
        }
        p.data = vec![Bytes::new(); p.blocks.len()];
        p.received = p.blocks.len() as u32 - p.payload_blocks;
        std::mem::take(&mut p.contributors)
    }

    /// `conn` will not answer its request for `b` (choked, rejected,
    /// disconnected or timed out).
    pub fn release(&mut self, conn: ConnId, b: BlockRef) {
        let Some(p) = self.partial.get_mut(&b.piece) else {
            return;
        };
        let Some(block) = p.blocks.get_mut((b.offset / self.block) as usize) else {
            return;
        };
        if let Block::Requested { first, second, at } = *block {
            *block = match (first == conn, second) {
                (true, None) => Block::Free,
                (true, Some(s)) => Block::Requested {
                    first: s,
                    second: None,
                    at,
                },
                (false, Some(s)) if s == conn => Block::Requested {
                    first,
                    second: None,
                    at,
                },
                _ => *block,
            };
        }
    }
}

/// Block `idx` of `piece`, of a piece whose first `end` bytes travel in
/// blocks of `block` bytes.
fn block_ref(piece: u32, idx: u32, block: u32, end: u32) -> BlockRef {
    BlockRef {
        piece,
        offset: idx * block,
        len: (end - idx * block).min(block),
    }
}

fn take_free(piece: u32, p: &mut Partial, conn: ConnId, now: Instant, max: usize, out: &mut Vec<BlockRef>, block: u32) {
    let mut taken = 0;
    for (i, b) in p.blocks.iter_mut().enumerate() {
        if taken >= max {
            return;
        }
        if matches!(b, Block::Free) {
            *b = Block::Requested {
                first: conn,
                second: None,
                at: now,
            };
            out.push(block_ref(piece, i as u32, block, p.end));
            taken += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use muzamana_torrent::bencode::Value;

    use super::*;
    use crate::wire::{BLOCK, MAX_BLOCK};

    fn info(len: u64, piece_length: u64) -> Arc<Info> {
        let n = len.div_ceil(piece_length) as usize;
        let v = Value::dict([
            ("name", Value::bytes("t")),
            ("piece length", Value::Int(piece_length as i64)),
            ("pieces", Value::Bytes(vec![0; n * 20])),
            ("length", Value::Int(len as i64)),
        ]);
        Arc::new(Info::from_bytes(&v.encode()).unwrap())
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn sequential_picks_in_order_and_completes() {
        let info = info(3 * 32768 + 100, 32768);
        let mut p = Picker::new(info.clone(), Bitfield::new(4), Order::Sequential, BLOCK);
        let all = Bitfield::full(4);
        let now = Instant::now();
        let mut out = Vec::new();
        p.pick(1, &all, 3, now, SECOND * 60, &mut out);
        assert_eq!(
            out.iter().map(|b| (b.piece, b.offset)).collect::<Vec<_>>(),
            vec![(0, 0), (0, BLOCK), (1, 0)]
        );
        // The rest of the new blocks, then, with every piece started, the
        // endgame: connection 1's blocks again.
        let mut out2 = Vec::new();
        p.pick(2, &all, 10, now, SECOND * 60, &mut out2);
        assert_eq!(
            out2.iter().map(|b| (b.piece, b.offset, b.len)).collect::<Vec<_>>(),
            vec![
                (1, BLOCK, BLOCK),
                (2, 0, BLOCK),
                (2, BLOCK, BLOCK),
                (3, 0, 100),
                (0, 0, BLOCK),
                (0, BLOCK, BLOCK),
                (1, 0, BLOCK)
            ]
        );

        let unique: Vec<BlockRef> = out.iter().chain(&out2[..4]).copied().collect();
        assert_eq!(p.received().filter(|r| r.1 > 0).count(), 0);
        let mut done = Vec::new();
        for b in &unique {
            match p.on_block(1, *b, Bytes::from(vec![(b.offset / BLOCK) as u8; b.len as usize])) {
                BlockOutcome::Accepted {
                    piece: Some(blocks), ..
                } => done.push((b.piece, blocks)),
                BlockOutcome::Accepted { piece: None, .. } => {}
                other => panic!("{other:?}"),
            }
        }
        // Received in full, the last piece's short block included, but not
        // yet verified.
        assert_eq!(
            p.received().collect::<Vec<_>>(),
            vec![(0, 32768), (1, 32768), (2, 32768), (3, 100)]
        );
        // Each piece is handed over once, with its blocks in order.
        assert_eq!(done.iter().map(|d| d.0).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        assert_eq!(
            done[0].1.iter().map(|b| (b.len(), b[0])).collect::<Vec<_>>(),
            vec![(16384, 0), (16384, 1)]
        );
        assert_eq!(done[3].1.iter().map(Bytes::len).collect::<Vec<_>>(), vec![100]);
        for (piece, _) in done {
            assert!(p.on_verified(piece, true).is_empty());
        }
        assert!(p.is_complete());
    }

    #[test]
    fn failed_pieces_start_over_and_blame_senders() {
        let info = info(32768, 32768);
        let mut p = Picker::new(info, Bitfield::new(1), Order::Sequential, BLOCK);
        let all = Bitfield::full(1);
        let mut out = Vec::new();
        p.pick(7, &all, 10, Instant::now(), SECOND, &mut out);
        assert!(matches!(
            p.on_block(7, out[0], Bytes::new()),
            BlockOutcome::Accepted { piece: None, .. }
        ));
        assert!(matches!(
            p.on_block(7, out[1], Bytes::new()),
            BlockOutcome::Accepted { piece: Some(_), .. }
        ));
        assert_eq!(p.on_verified(0, false), vec![7]);
        let mut again = Vec::new();
        p.pick(8, &all, 10, Instant::now(), SECOND, &mut again);
        assert_eq!(again, out);
    }

    #[test]
    fn duplicates_only_in_endgame_or_when_stale() {
        let info = info(4 * BLOCK as u64, 2 * BLOCK as u64);
        let mut p = Picker::new(info, Bitfield::new(2), Order::Sequential, BLOCK);
        let all = Bitfield::full(2);
        let t0 = Instant::now();
        let mut a = Vec::new();
        p.pick(1, &all, 2, t0, SECOND * 30, &mut a);
        // Piece 1 is still unstarted, so connection 2 starts it rather than
        // duplicating connection 1's blocks.
        let mut b = Vec::new();
        p.pick(2, &all, 4, t0, SECOND * 30, &mut b);
        assert_eq!(b.iter().map(|x| x.piece).collect::<Vec<_>>(), vec![1, 1, 0, 0]);
        // Only piece 1's blocks have a single requester left.
        let mut c = Vec::new();
        p.pick(3, &all, 4, t0, SECOND * 30, &mut c);
        assert_eq!(c.iter().map(|x| x.piece).collect::<Vec<_>>(), vec![1, 1]);
        let mut d = Vec::new();
        p.pick(4, &all, 4, t0, SECOND * 30, &mut d);
        assert!(d.is_empty());

        // The first copy to arrive wins; the other requester is cancelled.
        assert_eq!(
            p.on_block(2, a[0], Bytes::new()),
            BlockOutcome::Accepted {
                cancel: Some(1),
                piece: None
            }
        );
        assert_eq!(p.on_block(1, a[0], Bytes::new()), BlockOutcome::Duplicate);
    }

    #[test]
    fn stale_requests_are_reissued() {
        let info = info(8 * BLOCK as u64, 2 * BLOCK as u64);
        let mut p = Picker::new(info, Bitfield::new(4), Order::Sequential, BLOCK);
        let only0 = {
            let mut b = Bitfield::new(4);
            b.set(0);
            b
        };
        let t0 = Instant::now();
        let mut a = Vec::new();
        p.pick(1, &only0, 8, t0, SECOND * 5, &mut a);
        assert_eq!(a.len(), 2);
        let mut b = Vec::new();
        p.pick(2, &only0, 8, t0 + SECOND, SECOND * 5, &mut b);
        assert!(b.is_empty());
        p.pick(2, &only0, 8, t0 + SECOND * 6, SECOND * 5, &mut b);
        assert_eq!(b, a);
    }

    #[test]
    fn unwanted_pieces_are_skipped_and_do_not_block_completion() {
        let info = info(4 * BLOCK as u64, BLOCK as u64);
        let mut p = Picker::new(info, Bitfield::new(4), Order::Sequential, BLOCK);
        let all = Bitfield::full(4);
        let mut a = Vec::new();
        p.pick(1, &all, 1, Instant::now(), SECOND, &mut a);
        assert_eq!(a[0].piece, 0);
        p.unwant(0);
        p.unwant(2);
        assert_eq!(p.on_block(1, a[0], Bytes::new()), BlockOutcome::Unexpected);
        let mut b = Vec::new();
        p.pick(1, &all, 10, Instant::now(), SECOND * 100, &mut b);
        assert_eq!(b.iter().map(|x| x.piece).collect::<Vec<_>>(), vec![1, 3]);
        for x in &b {
            assert!(matches!(
                p.on_block(1, *x, Bytes::new()),
                BlockOutcome::Accepted { piece: Some(_), .. }
            ));
            p.on_verified(x.piece, true);
        }
        assert!(p.is_complete());
        assert!(!p.wants_from(&all));
    }

    #[test]
    fn releases_return_blocks() {
        let info = info(BLOCK as u64, BLOCK as u64);
        let mut p = Picker::new(info, Bitfield::new(1), Order::RarestFirst, BLOCK);
        let all = Bitfield::full(1);
        let mut a = Vec::new();
        p.pick(1, &all, 1, Instant::now(), SECOND, &mut a);
        p.release(1, a[0]);
        let mut b = Vec::new();
        p.pick(2, &all, 1, Instant::now(), SECOND * 100, &mut b);
        assert_eq!(a, b);
        assert_eq!(
            p.on_block(2, BlockRef { len: 5, ..a[0] }, Bytes::new()),
            BlockOutcome::Unexpected
        );
    }

    #[test]
    fn larger_blocks_divide_pieces_alike() {
        const M: u32 = MAX_BLOCK;
        let blocks = |p: &mut Picker, pieces: u32| {
            let mut out = Vec::new();
            p.pick(1, &Bitfield::full(pieces), 10, Instant::now(), SECOND, &mut out);
            out
        };
        // Pieces of three blocks, the last piece two and a half.
        let mut p = Picker::new(
            info(11 * M as u64 / 2, 3 * M as u64),
            Bitfield::new(2),
            Order::Sequential,
            M,
        );
        let out = blocks(&mut p, 2);
        assert_eq!(
            out.iter().map(|b| (b.piece, b.offset, b.len)).collect::<Vec<_>>(),
            vec![
                (0, 0, M),
                (0, M, M),
                (0, 2 * M, M),
                (1, 0, M),
                (1, M, M),
                (1, 2 * M, M / 2)
            ]
        );
        let standard = BlockRef {
            piece: 0,
            offset: 0,
            len: BLOCK,
        };
        assert_eq!(p.on_block(1, standard, Bytes::new()), BlockOutcome::Unexpected);
        for b in &out {
            assert!(matches!(
                p.on_block(1, *b, Bytes::from(vec![0; b.len as usize])),
                BlockOutcome::Accepted { .. }
            ));
        }
        assert_eq!(
            p.received().collect::<Vec<_>>(),
            vec![(0, 3 * M as u64), (1, 5 * M as u64 / 2)]
        );

        // A piece smaller than a block is one block.
        let mut p = Picker::new(info(2 * M as u64, M as u64 / 2), Bitfield::new(4), Order::Sequential, M);
        let out = blocks(&mut p, 4);
        assert_eq!(out.len(), 4);
        assert!(out.iter().all(|b| b.offset == 0 && b.len == M / 2));
    }

    /// A torrent of a 300 KiB file, padding to the end of its 512 KiB
    /// piece, and a file of a piece.
    fn padded() -> Arc<Info> {
        let file = |path: &str, length: u64, attr: &str| {
            Value::dict([
                ("length", Value::Int(length as i64)),
                ("path", Value::List(vec![Value::bytes(path)])),
                ("attr", Value::bytes(attr)),
            ])
        };
        let files = vec![
            file("a", 300 << 10, ""),
            file("pad", 212 << 10, "p"),
            file("b", 512 << 10, ""),
        ];
        let v = Value::dict([
            ("name", Value::bytes("t")),
            ("piece length", Value::Int(512 << 10)),
            ("pieces", Value::Bytes(vec![0; 2 * 20])),
            ("files", Value::List(files)),
        ]);
        Arc::new(Info::from_bytes(&v.encode()).unwrap())
    }

    #[test]
    fn padding_stays_behind_in_larger_blocks() {
        let mut p = Picker::new(padded(), Bitfield::new(2), Order::Sequential, MAX_BLOCK);
        let mut out = Vec::new();
        p.pick(1, &Bitfield::full(2), 10, Instant::now(), SECOND, &mut out);
        // The first file ends at 300 KiB, so its last block stops at 304 KiB,
        // where a standard block would, and the padding after is not asked for.
        assert_eq!(
            out.iter()
                .map(|b| (b.piece, b.offset >> 10, b.len >> 10))
                .collect::<Vec<_>>(),
            vec![
                (0, 0, 128),
                (0, 128, 128),
                (0, 256, 48),
                (1, 0, 128),
                (1, 128, 128),
                (1, 256, 128),
                (1, 384, 128)
            ]
        );
        let whole = BlockRef {
            len: MAX_BLOCK,
            ..out[2]
        };
        assert_eq!(p.on_block(1, whole, Bytes::new()), BlockOutcome::Unexpected);
        assert!(matches!(
            p.on_block(1, out[2], Bytes::from(vec![0; out[2].len as usize])),
            BlockOutcome::Accepted { .. }
        ));
    }

    #[test]
    fn pieces_in_progress_are_bounded() {
        const PIECE: u64 = 16 << 20;
        let pieces = 8;
        let mut p = Picker::new(
            info(pieces * PIECE, PIECE),
            Bitfield::new(pieces as u32),
            Order::Sequential,
            MAX_BLOCK,
        );
        let all = Bitfield::full(pieces as u32);
        let mut out = Vec::new();
        p.pick(1, &all, 100_000, Instant::now(), SECOND * 100, &mut out);
        let started = (MAX_IN_PROGRESS / PIECE) as usize;
        assert_eq!(p.partial_count(), started);
        assert_eq!(out.len(), started * (PIECE / MAX_BLOCK as u64) as usize);
        // Nothing more until one is done.
        let mut more = Vec::new();
        p.pick(2, &all, 100_000, Instant::now(), SECOND * 100, &mut more);
        assert!(more.iter().all(|b| (b.piece as usize) < started));
        p.on_verified(0, true);
        more.clear();
        p.pick(2, &all, 100_000, Instant::now(), SECOND * 100, &mut more);
        assert!(more.iter().any(|b| b.piece as usize == started));

        // The largest piece a torrent may have still starts, alone.
        let big = muzamana_torrent::info::MAX_PIECE_LENGTH;
        let mut p = Picker::new(info(2 * big, big), Bitfield::new(2), Order::Sequential, MAX_BLOCK);
        out.clear();
        p.pick(1, &Bitfield::full(2), 100_000, Instant::now(), SECOND * 100, &mut out);
        assert_eq!(p.partial_count(), 1);
    }
}
