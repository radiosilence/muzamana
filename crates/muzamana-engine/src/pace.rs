//! Keeps a connection's send buffer below the point where the kernel stops
//! calling the socket writable.
//!
//! Linux grows a TCP socket's send buffer with the congestion window, up to
//! `tcp_wmem[2]` (4 MiB by default), and reports the socket writable while a
//! third of the buffer is free. Programs built on `poll`, such as ssh, rsync
//! and nc, write only while it is, and so keep that third free; an event loop
//! that writes until the kernel refuses more fills all of it. Where the window
//! is larger than the buffer, as in BBR's start-up on a fast path with a
//! delay of a few milliseconds or more, everything in the buffer goes out, and
//! what the path does not hold queues at its bottleneck until packets drop.
//! Writing no more than fits below the writable point keeps the third free as
//! those programs do. Each write is then about what the latest
//! acknowledgements freed, so it leaves as a burst of that size rather than as
//! 64 KiB segments.
//!
//! Most of what such a buffer holds is in flight, so the kernel usually sends
//! the end of one write before the next arrives. A write that ends part-way
//! through a segment would send that part as a short segment of its own,
//! which costs a packet for less data, so writes are cut at whole segments.
//!
//! On other systems, and on transports that are not a TCP socket, writes go
//! out as the stream takes them.

use std::io;

/// A duplicate of a connection's TCP socket: enough to read how full its
/// send buffer is and to wait for room in it, whatever the stream on top.
#[cfg(target_os = "linux")]
pub type Socket = std::os::fd::OwnedFd;
#[cfg(not(target_os = "linux"))]
pub type Socket = std::convert::Infallible;

/// The socket under `s`, where writes to it can be paced.
pub fn socket(s: &tokio::net::TcpStream) -> Option<Socket> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        s.as_fd().try_clone_to_owned().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = s;
        None
    }
}

pub struct Pacer {
    #[cfg(target_os = "linux")]
    fd: tokio::io::unix::AsyncFd<Socket>,
    #[cfg(not(target_os = "linux"))]
    never: Socket,
}

impl Pacer {
    /// None if the socket cannot be watched or its buffer not read.
    pub fn new(socket: Socket) -> Option<Pacer> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            meminfo(socket.as_raw_fd()).ok()?;
            // SAFETY: the OwnedFd keeps the descriptor open, and naming the
            // same socket, for as long as the AsyncFd owns it.
            let fd = unsafe { tokio::io::unix::AsyncFd::register_with_interest(socket, tokio::io::Interest::WRITABLE) }
                .ok()?;
            Some(Pacer { fd })
        }
        #[cfg(not(target_os = "linux"))]
        match socket {}
    }

    /// Waits until the socket is writable, then returns how many bytes fit
    /// below the point where it stops being so, and no fewer than `least`:
    /// right at that point a write of `least` still goes out whole.
    pub async fn room(&self, least: usize) -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let fd = self.fd.as_raw_fd();
            loop {
                let mut ready = self.fd.writable().await?;
                let (sndbuf, queued) = meminfo(fd)?;
                if let Some(n) = room(sndbuf, queued) {
                    return Ok(whole_segments(n, maxseg(fd)).max(least));
                }
                // poll() finding the socket full is what asks the kernel to
                // wake its waiters once a third is free again; if it is free
                // already, the kernel's own test says so here.
                if writable(fd) {
                    return Ok(least);
                }
                ready.clear_ready();
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = least;
            match self.never {}
        }
    }
}

/// What can be added to a send buffer of `sndbuf` bytes holding `queued`
/// before the kernel stops calling it writable, which it does once less than
/// half of what is queued is free; None if that point is passed.
#[cfg(any(target_os = "linux", test))]
fn room(sndbuf: u32, queued: u32) -> Option<usize> {
    let free = sndbuf as i64 - queued as i64 - (queued >> 1) as i64;
    (free >= 0).then_some((free * 2 / 3) as usize)
}

/// `n` cut down to whole segments of `mss` bytes, where it holds one.
#[cfg(any(target_os = "linux", test))]
fn whole_segments(n: usize, mss: usize) -> usize {
    if mss == 0 || n < mss { n } else { n - n % mss }
}

/// The connection's segment size, or 0 if the kernel does not say.
#[cfg(target_os = "linux")]
fn maxseg(fd: std::os::fd::RawFd) -> usize {
    let mut v: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: v and len describe a buffer the kernel may fill.
    let r = unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, libc::TCP_MAXSEG, (&raw mut v).cast(), &mut len) };
    if r == 0 { usize::try_from(v).unwrap_or(0) } else { 0 }
}

/// The socket's send buffer size and the bytes queued in it, both counted as
/// the kernel charges them.
#[cfg(target_os = "linux")]
fn meminfo(fd: std::os::fd::RawFd) -> io::Result<(u32, u32)> {
    // Indexes into SO_MEMINFO's array, from linux/sock_diag.h.
    const SNDBUF: usize = 3;
    const WMEM_QUEUED: usize = 5;
    let mut m = [0u32; 9];
    let mut len = std::mem::size_of_val(&m) as libc::socklen_t;
    // SAFETY: m and len describe a buffer the kernel may fill.
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_MEMINFO, m.as_mut_ptr().cast(), &mut len) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((m[SNDBUF], m[WMEM_QUEUED]))
}

#[cfg(target_os = "linux")]
fn writable(fd: std::os::fd::RawFd) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one pollfd, no waiting.
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents & libc::POLLOUT != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_ends_where_a_third_of_the_buffer_is_free() {
        assert_eq!(room(3_000_000, 0), Some(2_000_000));
        assert_eq!(room(3_000_000, 1_500_000), Some(500_000));
        assert_eq!(room(3_000_000, 2_000_000), Some(0));
        assert_eq!(room(3_000_000, 2_000_002), None);
        assert_eq!(room(16_384, 16_384), None);
    }

    #[test]
    fn writes_end_on_a_segment() {
        assert_eq!(whole_segments(100_000, 1228), 99_468);
        assert_eq!(whole_segments(1000, 1228), 1000);
        assert_eq!(whole_segments(100_000, 0), 100_000);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_fresh_connection_has_room() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = tokio::net::TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let _s = l.accept().await.unwrap();
        let p = Pacer::new(socket(&c).unwrap()).unwrap();
        assert!(p.room(1).await.unwrap() > 0);
    }
}
