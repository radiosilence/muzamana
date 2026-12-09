//! Fetching a torrent's info dictionary from its peers (BEP 9), which is how
//! a magnet link becomes a torrent.

use std::collections::HashSet;
use std::io;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use muzamana_torrent::{Info, InfoHash};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::codec::Framed;

use crate::ext::{ExtHandshake, MAX_METADATA, METADATA_PIECE, MetadataMsg, UT_METADATA};
use crate::pace::Socket;
use crate::transport::{Connector, Link, PeerAddr, PeerStream};
use crate::wire::{Codec, Handshake, Message};

/// How long one peer gets to hand over the whole dictionary.
const PER_PEER: Duration = Duration::from_secs(30);
/// Memory held for messages kept from a peer while fetching, for its
/// connection's handoff: room for a bitfield of any torrent, or a have for
/// each of some 200,000 pieces.
const MAX_EARLY_BYTES: usize = 8 << 20;

/// The connection the metadata came over, for the torrent to take as its
/// first connection to that peer ([`crate::TorrentSpec::handoffs`]): the
/// data then starts without another connection and its handshakes, and on
/// a window that has already grown.
pub struct Handoff {
    pub(crate) addr: PeerAddr,
    pub(crate) stream: PeerStream,
    pub(crate) socket: Option<Socket>,
    pub(crate) theirs: Handshake,
    pub(crate) link: Link,
    pub(crate) early: Early,
}

/// What the peer sent that a metadata fetch did not use: its extension
/// handshake, what it has, and bytes read past the last whole message.
#[derive(Default)]
pub(crate) struct Early {
    pub messages: Vec<Message>,
    pub unread: BytesMut,
}

impl Handoff {
    pub fn addr(&self) -> &PeerAddr {
        &self.addr
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn unsupported(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg)
}

/// Fetches the info dictionary for `hash` from the peer at `addr` and checks
/// it against the hash, returning it with the connection it came over.
pub async fn fetch_from(
    connector: &Connector,
    addr: &PeerAddr,
    hash: InfoHash,
    peer_id: [u8; 20],
    client: &str,
) -> io::Result<(Info, Handoff)> {
    tokio::time::timeout(PER_PEER, fetch_inner(connector, addr, hash, peer_id, client))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{addr} did not send the metadata in time"),
            )
        })?
}

async fn fetch_inner(
    connector: &Connector,
    addr: &PeerAddr,
    hash: InfoHash,
    peer_id: [u8; 20],
    client: &str,
) -> io::Result<(Info, Handoff)> {
    let (mut stream, link, socket) = connector.connect_socket(addr).await?;
    Handshake::new(hash, peer_id, false).write(&mut stream).await?;
    let theirs = Handshake::read(&mut stream).await?;
    if theirs.info_hash != hash {
        return Err(invalid("peer answered for another torrent"));
    }
    if !theirs.supports_extensions() {
        return Err(unsupported("peer does not speak the extension protocol"));
    }
    if theirs.peer_id == peer_id {
        return Err(io::Error::other("connected to ourselves"));
    }
    let mut framed = Framed::new(stream, Codec);
    // What we hold is not known until the metadata is, and a bitfield may
    // only come first: a fast peer is told we have nothing, and the torrent
    // that takes the connection over announces its pieces one by one.
    if theirs.supports_fast() {
        framed.feed(Message::HaveNone).await?;
    }
    let ours = ExtHandshake {
        ut_metadata: Some(UT_METADATA),
        client: Some(client.to_string()),
        ..ExtHandshake::default()
    };
    framed
        .send(Message::Extended {
            id: 0,
            payload: ours.encode(),
        })
        .await?;

    let mut early = Vec::new();
    let mut early_bytes = 0usize;
    let mut pieces: Vec<Option<Bytes>> = Vec::new();
    let mut size = 0usize;
    let mut missing = usize::MAX;
    while missing > 0 {
        let Some(msg) = framed.next().await else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer closed the connection before sending the metadata",
            ));
        };
        match msg? {
            Message::Extended { id: 0, payload } if pieces.is_empty() => {
                let hs = ExtHandshake::parse(&payload).ok_or_else(|| invalid("bad extension handshake"))?;
                early.push(Message::Extended {
                    id: 0,
                    payload: payload.clone(),
                });
                let (Some(their_id), Some(len)) = (hs.ut_metadata, hs.metadata_size) else {
                    return Err(unsupported("peer does not serve metadata"));
                };
                if len == 0 || len > MAX_METADATA {
                    return Err(invalid(format!("peer offered {len} bytes of metadata")));
                }
                size = len as usize;
                let n = size.div_ceil(METADATA_PIECE);
                pieces = vec![None; n];
                missing = n;
                for p in 0..n as u32 {
                    framed
                        .feed(Message::Extended {
                            id: their_id,
                            payload: MetadataMsg::Request(p).encode(),
                        })
                        .await?;
                }
                framed.flush().await?;
            }
            Message::Extended {
                id: UT_METADATA,
                payload,
            } => match MetadataMsg::parse(&payload) {
                Some(MetadataMsg::Data { piece, total, data }) => {
                    let p = piece as usize;
                    let expect = METADATA_PIECE.min(size.saturating_sub(p * METADATA_PIECE));
                    if total as usize != size || p >= pieces.len() || data.len() != expect {
                        return Err(invalid("metadata piece does not fit the size offered"));
                    }
                    if pieces[p].replace(data).is_none() {
                        missing -= 1;
                    }
                }
                Some(MetadataMsg::Reject(_)) => return Err(unsupported("peer refused to send the metadata")),
                _ => {}
            },
            // Nothing was requested and the peer is choked, so blocks,
            // requests and their cancels mean nothing to the torrent;
            // neither do the messages it ignores.
            Message::KeepAlive
            | Message::Piece { .. }
            | Message::Request(_)
            | Message::Cancel(_)
            | Message::Reject(_)
            | Message::Suggest(_)
            | Message::AllowedFast(_)
            | Message::Port(_)
            | Message::Unknown { .. } => {}
            msg => {
                early_bytes += std::mem::size_of::<Message>()
                    + match &msg {
                        Message::Bitfield(b) | Message::Extended { payload: b, .. } => b.len(),
                        _ => 0,
                    };
                if early_bytes > MAX_EARLY_BYTES {
                    return Err(invalid("peer sent too much before the metadata"));
                }
                early.push(msg);
            }
        }
    }
    let mut raw = Vec::with_capacity(size);
    for p in pieces.into_iter().flatten() {
        raw.extend_from_slice(&p);
    }
    if InfoHash::of(&raw) != hash {
        return Err(invalid("metadata does not match the info hash"));
    }
    let info = Info::from_bytes(&raw).map_err(|e| invalid(e.to_string()))?;
    let parts = framed.into_parts();
    let handoff = Handoff {
        addr: addr.clone(),
        stream: parts.io,
        socket,
        theirs,
        link,
        early: Early {
            messages: early,
            unread: parts.read_buf,
        },
    };
    Ok((info, handoff))
}

/// Fetches the info dictionary for `hash` from the peers `addrs` yields,
/// asking up to `parallel` at once, until one delivers it. Fails once
/// `addrs` is closed and every peer it gave has failed. The connection of
/// the peer that delivered it comes with it.
pub async fn fetch(
    connector: Connector,
    hash: InfoHash,
    peer_id: [u8; 20],
    client: String,
    mut addrs: mpsc::UnboundedReceiver<PeerAddr>,
    parallel: usize,
) -> io::Result<(Info, Handoff)> {
    let parallel = parallel.max(1);
    let mut tried = HashSet::new();
    let mut running = JoinSet::new();
    let mut open = true;
    let mut last_error = None;
    loop {
        if running.is_empty() && !open {
            return Err(last_error
                .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no peers found for this torrent")));
        }
        tokio::select! {
            a = addrs.recv(), if open && running.len() < parallel => match a {
                Some(a) => {
                    if tried.insert(a.clone()) {
                        let (connector, client) = (connector.clone(), client.clone());
                        running.spawn(async move { fetch_from(&connector, &a, hash, peer_id, &client).await });
                    }
                }
                None => open = false,
            },
            Some(r) = running.join_next(), if !running.is_empty() => match r {
                Ok(Ok(got)) => return Ok(got),
                Ok(Err(e)) => {
                    tracing::debug!(%hash, "metadata fetch failed: {e}");
                    last_error = Some(e);
                }
                Err(e) => last_error = Some(io::Error::other(e)),
            },
        }
    }
}
