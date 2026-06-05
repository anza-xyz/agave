//! The `sendmmsg` module provides sendmmsg() API implementation

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
use libc::mmsghdr;
#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "macos"))]
use {
    crate::msghdr::create_msghdr,
    itertools::izip,
    libc::{iovec, sockaddr_storage},
    socket2::SockAddr,
    std::{mem::MaybeUninit, os::unix::io::AsRawFd},
};
use {
    solana_transaction_error::TransportError,
    std::{
        borrow::Borrow,
        io,
        net::{SocketAddr, UdpSocket},
    },
    thiserror::Error,
};
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
use {
    std::os::unix::io::{AsFd, BorrowedFd},
    std::time::Duration,
};

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct mmsghdr {
    pub msg_hdr: libc::msghdr,
    pub msg_len: libc::ssize_t,
}

#[derive(Debug, Default)]
pub struct SendPktsResult {
    num_sent: usize,
    bytes_sent: usize,
    num_skipped: usize,
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    bsd_retries: usize,
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    bsd_max_retried: usize,
}

impl SendPktsResult {
    pub fn num_sent(&self) -> usize {
        self.num_sent
    }

    pub fn bytes_sent(&self) -> usize {
        self.bytes_sent
    }

    pub fn num_skipped(&self) -> usize {
        self.num_skipped
    }

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    pub fn bsd_retries(&self) -> usize {
        self.bsd_retries
    }

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    pub fn bsd_max_retried(&self) -> usize {
        self.bsd_max_retried
    }

    fn accumulate(&mut self, rhs: SendPktsResult) -> &mut Self {
        self.num_sent += rhs.num_sent;
        self.bytes_sent += rhs.bytes_sent;
        self.num_skipped += rhs.num_skipped;
        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        {
            self.bsd_retries += rhs.bsd_retries;
            self.bsd_max_retried = std::cmp::max(
                self.bsd_max_retried,
                if rhs.bsd_max_retried != 0 {
                    rhs.bsd_max_retried
                } else {
                    self.bsd_retries
                },
            );
        }
        self
    }
}

#[derive(Debug, Error)]
pub enum SendPktsError {
    /// Fatal IO error during send, the socket can not be used any more.
    #[error("fatal IO error, the send path is broken")]
    IoError(io::Error),
}

impl From<SendPktsError> for TransportError {
    fn from(err: SendPktsError) -> Self {
        Self::Custom(format!("{err:?}"))
    }
}

/// Decide whether a failed send should abort the whole batch.
///
/// Only errors that make the socket itself unusable are fatal. Everything else is a
/// problem with one destination or transient backpressure. Those are expected in
/// normal operation and only cost us this one packet. On non-unix platforms we can not
/// tell the two apart, so we swallow everything.
fn check_fatal(err: io::Error) -> Result<(), SendPktsError> {
    #[cfg(unix)]
    match err.raw_os_error() {
        Some(libc::EMSGSIZE) => {
            debug_assert!(
                false,
                "packet exceeds the maximum UDP datagram size: {err:?}"
            );
        }
        Some(
            libc::EBADF
            | libc::ENOTSOCK
            | libc::EFAULT
            | libc::EPIPE
            | libc::EOPNOTSUPP
            | libc::EDESTADDRREQ,
        ) => {
            return Err(SendPktsError::IoError(err));
        }
        _ => (),
    }
    #[cfg(not(unix))]
    let _ = err;
    Ok(())
}

/// See the linux implementation of [`batch_send`].
// The type and lifetime constraints are overspecified to match 'linux' code.
#[cfg(not(any(target_os = "freebsd", target_os = "linux", target_os = "macos")))]
pub fn batch_send<'a, S, T: 'a + ?Sized>(
    sock: &UdpSocket,
    packets: impl IntoIterator<Item = (&'a T, S), IntoIter: ExactSizeIterator>,
) -> Result<SendPktsResult, SendPktsError>
where
    S: Borrow<SocketAddr>,
    &'a T: AsRef<[u8]>,
{
    let mut res = SendPktsResult::default();
    for (p, a) in packets {
        match sock.send_to(p.as_ref(), a.borrow()) {
            Ok(n) => {
                res.num_sent += 1;
                res.bytes_sent += n;
            }
            Err(err) => {
                check_fatal(err)?;
                res.num_skipped += 1;
            }
        }
    }
    Ok(res)
}

#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "macos"))]
fn mmsghdr_for_packet(
    packet: &[u8],
    dest: &SocketAddr,
    iov: &mut MaybeUninit<iovec>,
    addr: &mut MaybeUninit<sockaddr_storage>,
    hdr: &mut MaybeUninit<mmsghdr>,
) {
    iov.write(iovec {
        iov_base: packet.as_ptr() as *mut libc::c_void,
        iov_len: packet.len(),
    });
    let dest: SockAddr = (*dest).into();
    let msg_namelen = dest.len();
    // SAFETY: SockAddr zeroes remainder of sockaddr_storage after sockaddr_in or sockaddr_in6
    unsafe {
        addr.write(*dest.as_storage().view_as());
    }
    let msg_hdr = create_msghdr(addr, msg_namelen, iov);
    hdr.write(mmsghdr {
        msg_len: 0,
        msg_hdr,
    });
}

/// Send a single UDP datagram on BSD platforms, retrying in case of ENOBUFS.
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
fn single_sendmsg_retry(sock_fd: BorrowedFd, msg: &libc::msghdr) -> io::Result<SendPktsResult> {
    // On BSD platforms such as FreeBSD and MacOS, sending on UDP sockets works
    // rather differently than Linux. UDP sends (as opposed to receives) are
    // always unbuffered and never block. As such they are always reported as
    // ready for writing and after the send syscall returns, the datagram has
    // either been written to a network driver buffer to be sent or it has been
    // discarded, in which case ENOBUFS is returned.
    // In cases where no transmit ring buffers are available in the outbound
    // network, we retry after sleeping to allow time for the network card to
    // send enqueued packets and for the network driver to reclaim transmit
    // buffers.
    // Given a 1.25kb packet including headers & gaps is 10k bits, transmission
    // time at 1G is 0.01ms or 0.001ms at 10G, so a 1ms delay should allow
    // roughly 100 (1,000) tx descriptors to free up at 1G (10G) speeds.
    // The values below will retry the send up to four additional times after
    // delays of approximately 1ms, 2ms, 4ms and 8ms.
    const MAX_RETRIES: u8 = 4;
    const MAX_DELAY_SHIFT: u8 = 3;
    const INITIAL_DELAY_NS: u64 = 1_048_576;

    let mut retries: u8 = 0;

    loop {
        // On FreeBSD, sendmmsg is implemented in libc and loops over sendmsg
        // incurring syscall overhead on each packet and on MacOS, sendmmsg is
        // not implemented at all, so we use sendmsg instead.
        // SAFETY: msg was validly created by batch_send_max_iov()
        let n = unsafe { libc::sendmsg(sock_fd.as_raw_fd(), msg, libc::MSG_DONTWAIT) };
        if n >= 0 {
            return Ok(SendPktsResult {
                num_sent: 1,
                bytes_sent: n as usize,
                bsd_retries: retries as usize,
                ..SendPktsResult::default()
            });
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error().is_none_or(|e| e != libc::ENOBUFS) {
            // return immediately on any error other than ENOBUFS
            return Err(error);
        }
        if retries >= MAX_RETRIES {
            // give up after too many retries
            return Err(error);
        }
        let shift = retries.clamp(0, MAX_DELAY_SHIFT);
        let delay = Duration::from_nanos(INITIAL_DELAY_NS << shift);
        retries += 1;
        std::thread::sleep(delay);
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
fn sendmmsg_retry(sock: &UdpSocket, hdrs: &mut [mmsghdr]) -> Result<SendPktsResult, SendPktsError> {
    let mut res = SendPktsResult::default();

    for hdr in hdrs.iter_mut() {
        match single_sendmsg_retry(sock.as_fd(), &hdr.msg_hdr) {
            Ok(rhs) => {
                hdr.msg_len = rhs.bytes_sent as isize;
                res.accumulate(rhs);
            }
            Err(err) => {
                check_fatal(err)?;
                res.num_skipped += 1;
            }
        }
    }

    Ok(res)
}

#[cfg(target_os = "linux")]
fn sendmmsg_retry(sock: &UdpSocket, hdrs: &mut [mmsghdr]) -> Result<SendPktsResult, SendPktsError> {
    let sock_fd = sock.as_raw_fd();
    let mut res = SendPktsResult::default();

    let mut pkts = &mut *hdrs;
    while !pkts.is_empty() {
        let npkts = match unsafe { libc::sendmmsg(sock_fd, &mut pkts[0], pkts.len() as u32, 0) } {
            -1 => {
                check_fatal(io::Error::last_os_error())?;
                // skip over the failing packet
                res.num_skipped += 1;
                1_usize
            }
            n => {
                // if we fail to send all packets we advance to the failing
                // packet and retry in order to capture the error code
                debug_assert!(n >= 0);
                let n = n as usize;
                res.num_sent += n;
                for pkt in pkts.iter().take(n) {
                    res.bytes_sent += pkt.msg_len as usize;
                }
                n
            }
        };
        pkts = &mut pkts[npkts..];
    }

    Ok(res)
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
const MAX_IOV: usize = libc::IOV_MAX as usize;

#[cfg(target_os = "linux")]
const MAX_IOV: usize = libc::UIO_MAXIOV as usize;

#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "macos"))]
fn batch_send_max_iov<'a, S, T: 'a + ?Sized>(
    sock: &UdpSocket,
    packets: impl IntoIterator<Item = (&'a T, S), IntoIter: ExactSizeIterator>,
) -> Result<SendPktsResult, SendPktsError>
where
    S: Borrow<SocketAddr>,
    &'a T: AsRef<[u8]>,
{
    let packets = packets.into_iter();
    let num_packets = packets.len();
    debug_assert!(num_packets <= MAX_IOV);

    let mut iovs = [MaybeUninit::uninit(); MAX_IOV];
    let mut addrs = [MaybeUninit::uninit(); MAX_IOV];
    let mut hdrs = [MaybeUninit::uninit(); MAX_IOV];

    // izip! will iterate packets.len() times, leaving hdrs, iovs, and addrs initialized only up to packets.len()
    for ((pkt, dest), hdr, iov, addr) in izip!(packets, &mut hdrs, &mut iovs, &mut addrs) {
        mmsghdr_for_packet(pkt.as_ref(), dest.borrow(), iov, addr, hdr);
    }

    // SAFETY: The first `packets.len()` elements of `hdrs`, `iovs`, and `addrs` are
    // guaranteed to be initialized by `mmsghdr_for_packet` before this loop.
    let hdrs_slice =
        unsafe { std::slice::from_raw_parts_mut(hdrs.as_mut_ptr() as *mut mmsghdr, num_packets) };

    let result = sendmmsg_retry(sock, hdrs_slice);

    // SAFETY: The first `packets.len()` elements of `hdrs`, `iovs`, and `addrs` are
    // guaranteed to be initialized by `mmsghdr_for_packet` before this loop.
    for (hdr, iov, addr) in izip!(&mut hdrs, &mut iovs, &mut addrs).take(num_packets) {
        unsafe {
            hdr.assume_init_drop();
            iov.assume_init_drop();
            addr.assume_init_drop();
        }
    }

    result
}

/// Send every `(packet, destination)` pair over `sock`.
///
/// Returns the number of packets that were sent successfully. Failures for individual
/// destinations are expected and are not reported. An Err is returned only when the
/// send failed for a reason that makes the socket permanently unusable.
// Need &'a to ensure that raw packet pointers obtained in mmsghdr_for_packet
// stay valid.
#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "macos"))]
pub fn batch_send<'a, S, T: 'a + ?Sized>(
    sock: &UdpSocket,
    packets: impl IntoIterator<Item = (&'a T, S), IntoIter: ExactSizeIterator>,
) -> Result<SendPktsResult, SendPktsError>
where
    S: Borrow<SocketAddr>,
    &'a T: AsRef<[u8]>,
{
    let mut packets = packets.into_iter();
    let mut res = SendPktsResult::default();
    loop {
        let chunk = packets.by_ref().take(MAX_IOV);
        if chunk.len() == 0 {
            break;
        }
        // On error the socket is dead, do not bother with the remaining chunks.
        res.accumulate(batch_send_max_iov(sock, chunk)?);
    }
    Ok(res)
}

/// Send the same `packet` to every destination in `dests`.
///
/// Shares the semantics of [`batch_send`]: unreachable destinations only lower
/// the returned count, an error means the socket is permanently unusable.
pub fn multi_target_send<S, T>(
    sock: &UdpSocket,
    packet: T,
    dests: &[S],
) -> Result<SendPktsResult, SendPktsError>
where
    S: Borrow<SocketAddr>,
    T: AsRef<[u8]>,
{
    let dests = dests.iter().map(Borrow::borrow);
    let pkts = dests.map(|addr| (&packet, addr));
    batch_send(sock, pkts)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use {crate::sendmmsg::SendPktsError, std::net::UdpSocket};
    use {
        crate::{
            packet::BytesPacketBatch,
            recvmmsg::{PacketBufferPool, recv_mmsg},
            sendmmsg::{batch_send, multi_target_send},
        },
        solana_net_utils::sockets::bind_to_localhost_unique,
        solana_packet::PACKET_DATA_SIZE,
        std::{
            assert_matches,
            net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
        },
    };

    #[test]
    pub fn test_send_mmsg_one_dest() {
        let reader = bind_to_localhost_unique().expect("should bind - reader");
        let addr = reader.local_addr().unwrap();
        let sender = bind_to_localhost_unique().expect("should bind - sender");

        let packets: Vec<_> = (0..32).map(|_| vec![0u8; PACKET_DATA_SIZE]).collect();
        let packet_refs: Vec<_> = packets.iter().map(|p| (&p[..], &addr)).collect();

        let num_sent = batch_send(&sender, packet_refs)
            .expect("socket should be usable")
            .num_sent;
        assert_eq!(num_sent, 32);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(32, recv);
    }

    #[test]
    pub fn test_send_mmsg_multi_dest() {
        let reader = bind_to_localhost_unique().expect("should bind - reader 1");
        let addr = reader.local_addr().unwrap();

        let reader2 = bind_to_localhost_unique().expect("should bind - reader 2");
        let addr2 = reader2.local_addr().unwrap();

        let sender = bind_to_localhost_unique().expect("should bind - sender");

        let packets: Vec<_> = (0..32).map(|_| vec![0u8; PACKET_DATA_SIZE]).collect();
        let packet_refs: Vec<_> = packets
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if i < 16 {
                    (&p[..], &addr)
                } else {
                    (&p[..], &addr2)
                }
            })
            .collect();

        let num_sent = batch_send(&sender, packet_refs)
            .expect("socket should be usable")
            .num_sent;
        assert_eq!(num_sent, 32);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(16, recv);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader2, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(16, recv);
    }

    #[test]
    pub fn test_multicast_msg() {
        let reader = bind_to_localhost_unique().expect("should bind - reader 1");
        let addr = reader.local_addr().unwrap();

        let reader2 = bind_to_localhost_unique().expect("should bind - reader 2");
        let addr2 = reader2.local_addr().unwrap();

        let reader3 = bind_to_localhost_unique().expect("should bind - reader 3");
        let addr3 = reader3.local_addr().unwrap();

        let reader4 = bind_to_localhost_unique().expect("should bind - reader 4");
        let addr4 = reader4.local_addr().unwrap();

        let sender = bind_to_localhost_unique().expect("should bind - reader 5");

        let payload: &[u8] = &[];
        let num_sent = multi_target_send(&sender, payload, &[&addr, &addr2, &addr3, &addr4])
            .expect("socket should be usable")
            .num_sent;
        assert_eq!(num_sent, 4);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(1, recv);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader2, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(1, recv);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader3, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(1, recv);

        let mut packets = BytesPacketBatch::with_capacity(32);
        let recv = recv_mmsg(&reader4, &mut packets, &mut PacketBufferPool::new()).unwrap();
        assert_eq!(1, recv);
    }

    #[test]
    fn test_intermediate_failures_mismatched_bind() {
        let packets: Vec<_> = (0..3).map(|_| vec![0u8; PACKET_DATA_SIZE]).collect();
        let ip4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let ip6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080);
        let packet_refs: Vec<_> = vec![
            (&packets[0][..], &ip4),
            (&packets[1][..], &ip6),
            (&packets[2][..], &ip4),
        ];
        let dest_refs: Vec<_> = vec![&ip4, &ip6, &ip4];

        let sender = bind_to_localhost_unique().expect("should bind - sender");
        assert_matches!(
            batch_send(&sender, packet_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 2),
            "a destination with a mismatched IP version must be skipped, not fatal"
        );
        assert_matches!(
            multi_target_send(&sender, &packets[0], &dest_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 2),
            "a destination with a mismatched IP version must be skipped, not fatal"
        );
    }

    #[test]
    fn test_intermediate_failures_unreachable_address() {
        let packets: Vec<_> = (0..5).map(|_| vec![0u8; PACKET_DATA_SIZE]).collect();
        let ipv4local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let ipv4broadcast = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), 8080);
        let sender = bind_to_localhost_unique().expect("should bind - sender");

        // test intermediate failures for batch_send
        let packet_refs: Vec<_> = vec![
            (&packets[0][..], &ipv4local),
            (&packets[1][..], &ipv4broadcast),
            (&packets[2][..], &ipv4local),
            (&packets[3][..], &ipv4broadcast),
            (&packets[4][..], &ipv4local),
        ];
        assert_matches!(
            batch_send(&sender, packet_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 3),
            "unreachable destinations in the middle of a batch must be skipped, not fatal"
        );

        // test leading and trailing failures for batch_send
        let packet_refs: Vec<_> = vec![
            (&packets[0][..], &ipv4broadcast),
            (&packets[1][..], &ipv4local),
            (&packets[2][..], &ipv4broadcast),
            (&packets[3][..], &ipv4local),
            (&packets[4][..], &ipv4broadcast),
        ];
        assert_matches!(
            batch_send(&sender, packet_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 2),
            "unreachable destinations at the edges of a batch must be skipped, not fatal"
        );

        // test consecutive intermediate failures for batch_send
        let packet_refs: Vec<_> = vec![
            (&packets[0][..], &ipv4local),
            (&packets[1][..], &ipv4local),
            (&packets[2][..], &ipv4broadcast),
            (&packets[3][..], &ipv4broadcast),
            (&packets[4][..], &ipv4local),
        ];
        assert_matches!(
            batch_send(&sender, packet_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 3),
            "consecutive unreachable destinations must be skipped, not fatal"
        );

        // test intermediate failures for multi_target_send
        let dest_refs: Vec<_> = vec![
            &ipv4local,
            &ipv4broadcast,
            &ipv4local,
            &ipv4broadcast,
            &ipv4local,
        ];
        assert_matches!(
            multi_target_send(&sender, &packets[0], &dest_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 3),
            "unreachable destinations in the middle of a batch must be skipped, not fatal"
        );

        // test leading and trailing failures for multi_target_send
        let dest_refs: Vec<_> = vec![
            &ipv4broadcast,
            &ipv4local,
            &ipv4broadcast,
            &ipv4local,
            &ipv4broadcast,
        ];
        assert_matches!(
            multi_target_send(&sender, &packets[0], &dest_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 2),
            "unreachable destinations at the edges of a batch must be skipped, not fatal"
        );
    }

    #[test]
    fn test_all_destinations_unreachable() {
        let packets: Vec<_> = (0..3).map(|_| vec![0u8; PACKET_DATA_SIZE]).collect();
        let ipv4broadcast = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), 8080);
        let sender = bind_to_localhost_unique().expect("should bind - sender");

        let packet_refs: Vec<_> = packets.iter().map(|p| (&p[..], &ipv4broadcast)).collect();
        assert_matches!(
            batch_send(&sender, packet_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 0),
            "a usable socket must not report an error even if no destination is reachable"
        );

        let dest_refs: Vec<_> = vec![&ipv4broadcast, &ipv4broadcast, &ipv4broadcast];
        assert_matches!(
            multi_target_send(&sender, &packets[0], &dest_refs).map(|r| r.num_sent),
            Ok(/*num_sent:*/ 0),
            "a usable socket must not report an error even if no destination is reachable"
        );
    }

    /// A socket that is not actually a socket makes every send fail with
    /// `ENOTSOCK`, which is permanent and must surface as an error.
    #[test]
    #[cfg(unix)]
    fn test_fatal_error_not_a_socket() {
        use std::{
            fs::File,
            os::fd::{FromRawFd, IntoRawFd},
        };

        let devnull = File::open("/dev/null").expect("should open /dev/null");
        // SAFETY: `into_raw_fd` transfers ownership of a valid, open fd, so the
        // resulting `UdpSocket` is the sole owner and closes it exactly once.
        let not_a_socket = unsafe { UdpSocket::from_raw_fd(devnull.into_raw_fd()) };

        let packets: Vec<_> = (0..3).map(|_| vec![0u8; PACKET_DATA_SIZE]).collect();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let packet_refs: Vec<_> = packets.iter().map(|p| (&p[..], &addr)).collect();

        match batch_send(&not_a_socket, packet_refs) {
            Ok(res) => panic!(
                "a send on a non-socket fd must fail, sent {0}",
                res.num_sent
            ),
            Err(SendPktsError::IoError(ioerror)) => {
                assert_eq!(ioerror.raw_os_error(), Some(libc::ENOTSOCK));
            }
        }
    }
}
