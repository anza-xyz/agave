use {
    crate::PortRange,
    log::{error, info, warn},
    nix::sys::socket::{
        GetSockOpt, SetSockOpt,
        sockopt::{RcvBuf, SndBuf},
    },
    socket2::{Domain, Socket, Type},
    std::{
        io,
        net::{IpAddr, SocketAddr, TcpListener, UdpSocket},
    },
};
#[cfg(feature = "dev-context-only-utils")]
use {
    crate::test_port_allocator::unique_port_range_for_tests_internal, std::net::Ipv4Addr,
    std::ops::Range, tokio::net::UdpSocket as TokioUdpSocket,
};

// base port for deconflicted allocations
pub(crate) const UNIQUE_ALLOC_BASE_PORT: u16 = 2000;

/// Allocates a unique range of `size` ports for use in tests.
#[cfg(feature = "dev-context-only-utils")]
pub fn unique_port_range_for_tests(size: u16) -> Range<u16> {
    unique_port_range_for_tests_internal(size)
}

/// Retrieve a free 26-port slice for unit tests
///
/// When running under nextest, this will try to provide
/// a unique slice of port numbers (assuming no other nextest processes
/// are running on the same host) based on NEXTEST_TEST_GLOBAL_SLOT variable
/// The port ranges will be reused following nextest logic.
///
/// When running without nextest, this will only bump an atomic and eventually
/// panic when it runs out of port numbers to assign.
#[cfg(feature = "dev-context-only-utils")]
pub fn localhost_port_range_for_tests() -> (u16, u16) {
    let pr = unique_port_range_for_tests(26);
    (pr.start, pr.end)
}

/// Bind a `UdpSocket` to a unique port.
#[cfg(feature = "dev-context-only-utils")]
pub fn bind_to_localhost_unique() -> io::Result<UdpSocket> {
    SocketConfiguration::default().bind_udp(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        unique_port_range_for_tests(1).start.into(),
    )
}

pub fn bind_gossip_port_in_range(
    gossip_addr: &SocketAddr,
    port_range: PortRange,
    bind_ip_addr: IpAddr,
) -> (u16, (UdpSocket, TcpListener)) {
    let config = SocketConfiguration::default();
    bind_gossip_port_in_range_with_config(gossip_addr, port_range, bind_ip_addr, config)
}

pub fn bind_gossip_port_in_range_with_config(
    gossip_addr: &SocketAddr,
    port_range: PortRange,
    bind_ip_addr: IpAddr,
    config: SocketConfiguration,
) -> (u16, (UdpSocket, TcpListener)) {
    if gossip_addr.port() != 0 {
        (
            gossip_addr.port(),
            config
                .bind_udp_tcp(bind_ip_addr, gossip_addr.port().into())
                .unwrap_or_else(|e| {
                    panic!("gossip_addr bind_to port {}: {}", gossip_addr.port(), e)
                }),
        )
    } else {
        let pair = config
            .bind_udp_tcp(bind_ip_addr, port_range.into())
            .expect("Failed to bind");
        let port = pair.0.local_addr().unwrap().port();
        (port, pair)
    }
}

/// True on platforms that support advanced socket configuration
const PLATFORM_SUPPORTS_SOCKET_CONFIGS: bool = cfg!(not(any(windows, target_os = "ios")));

/// Represents a sequence of zero or more contiguous or port numbers.
/// If base is zero, the sequence will return a sequence of zeros,
/// otherwise base will auto-increment over the sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PortSpec {
    pub base: u16,
    pub size: u16,
}

impl PortSpec {
    /// Construct a new PortSpec with the given base and size.
    pub fn new(base: u16, size: u16) -> Self {
        PortSpec { base, size }
    }

    /// Construct a new PortSpec representing a single port number.
    pub fn single(port: u16) -> Self {
        PortSpec {
            base: port,
            size: 1,
        }
    }

    /// Construct a new PortSpec representing the range from lo to hi inclusive.
    pub fn range(lo: u16, hi: u16) -> Self {
        PortSpec {
            base: lo,
            size: hi.saturating_add(1).saturating_sub(lo),
        }
    }

    /// Return an iterator over the port numbers in the PortSpec.
    pub fn iter(&self) -> impl Iterator<Item = u16> {
        *self
    }
}

/// Construct a PortSpec representing a single port number.
impl From<u16> for PortSpec {
    fn from(port: u16) -> Self {
        Self::single(port)
    }
}

/// Construct a PortSpec from the given PortRange.
impl From<PortRange> for PortSpec {
    fn from(range: PortRange) -> Self {
        PortSpec {
            base: range.0,
            size: range.1.saturating_sub(range.0),
        }
    }
}

/// Iterate over the PortSpec. Ports will auto-increment if base is non-zero.
/// The iterator will not wrap past 65535.
impl Iterator for PortSpec {
    type Item = u16;

    fn next(&mut self) -> Option<<Self as Iterator>::Item> {
        #[allow(clippy::arithmetic_side_effects)]
        if self.size > 0 {
            let port = self.base;
            *self = if self.base == Self::Item::MAX {
                Self { base: 0, size: 0 }
            } else if self.base > 0 {
                Self {
                    base: self.base + 1,
                    size: self.size - 1,
                }
            } else {
                Self {
                    base: self.base,
                    size: self.size - 1,
                }
            };
            Some(port)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SocketConfiguration {
    reuseport: bool, // controls SO_REUSEPORT, this is not intended to be set explicitly
    recv_buffer_size: Option<usize>,
    send_buffer_size: Option<usize>,
    non_blocking: bool,
}

impl SocketConfiguration {
    /// Sets the receive buffer size for the socket (no effect on windows/ios).
    ///
    /// **Note:** On Linux the kernel will double the value you specify.
    /// For example, if you specify `16MB`, the kernel will configure the
    /// socket to use `32MB`.
    /// See: <https://man7.org/linux/man-pages/man7/socket.7.html>: SO_RCVBUF
    pub fn recv_buffer_size(mut self, size: Option<usize>) -> Self {
        self.recv_buffer_size = size;
        self
    }

    /// Sets the send buffer size for the socket (no effect on windows/ios)
    ///
    /// **Note:** On Linux the kernel will double the value you specify.
    /// For example, if you specify `16MB`, the kernel will configure the
    /// socket to use `32MB`.
    /// See: <https://man7.org/linux/man-pages/man7/socket.7.html>: SO_SNDBUF
    pub fn send_buffer_size(mut self, size: Option<usize>) -> Self {
        self.send_buffer_size = size;
        self
    }

    /// Configure the socket for non-blocking IO
    pub fn set_non_blocking(mut self, non_blocking: bool) -> Self {
        self.non_blocking = non_blocking;
        self
    }

    /// Create an unbound UDP socket and set the socket options
    fn build_udp_socket(&self) -> io::Result<Socket> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
        if PLATFORM_SUPPORTS_SOCKET_CONFIGS {
            // Set buffer sizes
            if let Some(recv_buffer_size) = self.recv_buffer_size {
                sock.set_recv_buffer_size(recv_buffer_size)?;
            }
            if let Some(send_buffer_size) = self.send_buffer_size {
                sock.set_send_buffer_size(send_buffer_size)?;
            }
            if self.reuseport {
                sock.set_reuse_port(true)?;
            }
        }
        sock.set_nonblocking(self.non_blocking)?;
        Ok(sock)
    }

    /// Create an unbound TCP socket and set the socket options
    /// Do not set socket buffer sizes; rely on OS buffer management.
    fn build_tcp_socket(&self) -> io::Result<Socket> {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        if PLATFORM_SUPPORTS_SOCKET_CONFIGS && self.reuseport {
            sock.set_reuse_port(true)?;
        }
        sock.set_nonblocking(self.non_blocking)?;
        Ok(sock)
    }

    /// Create a UDP socket bound to a given IP address and port specification.
    /// Attempt to bind it to the first available port in the given range.
    /// If no port is available, the socket is closed and an error is returned.
    pub fn bind_udp(&self, ip_addr: IpAddr, spec: PortSpec) -> io::Result<UdpSocket> {
        let sock = self.build_udp_socket()?;
        let mut last_err = None;
        for port in spec {
            let addr = SocketAddr::new(ip_addr, port);
            if let Err(err) = sock.bind(&addr.into()) {
                last_err = Some(err)
            } else {
                return Ok(sock.into());
            }
        }
        Err(io::Error::other(format!(
            "No available UDP ports in {spec:?}: {last_err:?}",
        )))
    }

    /// Create a UDP socket and a TCP listening socket, both bound to the same IP address and port specification.
    /// Attempt to bind them to the first common available port in the given range.
    /// If no common port is availble for both UDP and TCP, the sockets are closed and an error is returned.
    pub fn bind_udp_tcp(
        &self,
        ip_addr: IpAddr,
        spec: PortSpec,
    ) -> io::Result<(UdpSocket, TcpListener)> {
        // Binding both the UDP and TCP sockets to port zero will likely result
        // in both sockets being bound to different port numbers, which may or
        // may not be intended. As no code currently atttempts to do this, this
        // debug assertion has been left here to catch any code in future that
        // does. This is a debug assertion as strictly speaking binding to port
        // zero is defined behaviour and not an error, and should not incur over-
        // head at runtime in release code or potentially cause a panic.
        debug_assert!(spec.base != 0, "binding udp/tcp to port zero; {spec:?}");

        const BACKLOG: core::ffi::c_int = 128;
        let mut udp = self.build_udp_socket()?;
        let mut last_err = None;
        for port in spec {
            let addr = SocketAddr::new(ip_addr, port);
            if let Err(err) = udp.bind(&addr.into()) {
                last_err = Some(err)
            } else {
                let tcp = self.build_tcp_socket()?;
                // set SO_REUSEADDR to allow bind to port in TIME_WAIT state
                tcp.set_reuse_address(true)?;
                if let Err(err) = tcp.bind(&addr.into()) {
                    last_err = Some(err)
                } else {
                    tcp.listen(BACKLOG)?;
                    return Ok((udp.into(), tcp.into()));
                }
                // create new UDP socket to free up bound UDP port
                udp = self.build_udp_socket()?;
            }
        }
        Err(io::Error::other(format!(
            "No available common UDP/TCP ports in {spec:?}: {last_err:?}",
        )))
    }

    /// Take a bound UDP socket, set the SO_REUSEPORT socket option on it, and create N-1 additional
    /// UDP sockets bound to the same port. Note other socket options are set from the current
    /// SocketConfiguration object and are not copied from the passed in socket.
    pub fn bind_udp_reuse(&self, sock: UdpSocket, num: usize) -> io::Result<Vec<UdpSocket>> {
        if !PLATFORM_SUPPORTS_SOCKET_CONFIGS && num > 1 {
            warn!("bind_udp_reuse() only supports 1 socket on this platform ({num} requested)");
        }
        if !PLATFORM_SUPPORTS_SOCKET_CONFIGS || num <= 1 {
            Ok(vec![sock])
        } else {
            let addr = sock.local_addr()?;
            let ip = addr.ip();
            let port = addr.port().into();
            let config = SocketConfiguration {
                reuseport: true,
                ..*self
            };
            let sock: Socket = sock.into();
            sock.set_reuse_port(true)?;
            std::iter::once(Ok(sock.into()))
                .chain((1..num).map(|_| config.bind_udp(ip, port)))
                .collect()
        }
    }

    /// Create a vector of N UDP sockets bound to the same IP address and port.
    /// Attempt to bind them to the first available port in the given range.
    /// If no port is available, the sockets are closed and an error is returned.
    /// Note all sockets have the SO_REUSEPORT socket option set (depending on platfrom support).
    /// If plaform is unsupported, a vector of only one socket will be returned.
    pub fn multi_bind_udp(
        &self,
        ip_addr: IpAddr,
        spec: PortSpec,
        num: usize,
    ) -> io::Result<Vec<UdpSocket>> {
        let sock = self.bind_udp(ip_addr, spec)?;
        self.bind_udp_reuse(sock, num)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UdpSocketBufferLimits {
    pub recv_limit: Option<usize>,
    pub send_limit: Option<usize>,
}

impl UdpSocketBufferLimits {
    pub fn new() -> Self {
        let recv_limit = probe_max_udp_socket_buffer_size_capped(RcvBuf)
            .inspect(|sz| {
                info!("Maximum UDP socket receive buffer size is {sz}");
            })
            .inspect_err(|err| {
                error!("Maximum UDP socket receive buffer size could not be determined: {err}")
            })
            .ok();
        let send_limit = probe_max_udp_socket_buffer_size_capped(SndBuf)
            .inspect(|sz| {
                info!("Maximum UDP socket send buffer size is {sz}");
            })
            .inspect_err(|err| {
                error!("Maximum UDP socket send buffer size could not be determined: {err}")
            })
            .ok();
        Self {
            recv_limit,
            send_limit,
        }
    }

    pub fn recv_clamp(&self, desired_size: usize) -> Option<usize> {
        Some(
            self.recv_limit
                .map_or(desired_size, |sz| std::cmp::min(desired_size, sz)),
        )
    }

    pub fn send_clamp(&self, desired_size: usize) -> Option<usize> {
        Some(
            self.send_limit
                .map_or(desired_size, |sz| std::cmp::min(desired_size, sz)),
        )
    }
}

/// The probe_max_udp_socket_buffer_size() functions below will probe buffer sizes
/// up to this limit which should be both sufficiently large and within the
/// allowable range on all the platforms below. It has been conservatively
/// set to 64MiB which is sufficient for 50ms's worth of 10Gbit/s line rate data.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
const MAX_BUF_SIZE: usize = 67108864;

/// probe_max_udp_socket_buffer_size_capped() calls the platform specific probe
/// function and caps the result to MAX_BUF_SIZE. This is needed as the probe
/// function can return values in excess of MAX_BUF_SIZE in certain circumstances.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn probe_max_udp_socket_buffer_size_capped<T>(sock_opt: T) -> io::Result<usize>
where
    T: GetSockOpt<Val = usize> + SetSockOpt<Val = usize>,
{
    probe_max_udp_socket_buffer_size(sock_opt).map(|sz| std::cmp::min(MAX_BUF_SIZE, sz))
}
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
fn probe_max_udp_socket_buffer_size_capped<T>(_sock_opt: T) -> io::Result<usize>
where
    T: GetSockOpt<Val = usize> + SetSockOpt<Val = usize>,
{
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Linux normally always succeeds, clamping the size to the system limit.
/// A quirk of Linux is that it doubles buffer size internally and returns
/// the doubled buffer size when queried hence the division by two below.
#[cfg(target_os = "linux")]
fn probe_max_udp_socket_buffer_size<T>(sock_opt: T) -> io::Result<usize>
where
    T: GetSockOpt<Val = usize> + SetSockOpt<Val = usize>,
{
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    let mut sz = sock_opt.get(&sock)? / 2;
    if sz < MAX_BUF_SIZE && sock_opt.set(&sock, &MAX_BUF_SIZE).is_ok() {
        sz = sock_opt.get(&sock)? / 2;
    }
    Ok(sz)
}

/// MacOS will clamp the size to the system limit but will succeed the
/// first time if the clamped size is larger than the current value.
/// Subsequent attempts to increase a buffer that is already at max will
/// fail. Hence we intentionally disregard any error when requesting the
/// maximum buffer size.
#[cfg(target_os = "macos")]
fn probe_max_udp_socket_buffer_size<T>(sock_opt: T) -> io::Result<usize>
where
    T: GetSockOpt<Val = usize> + SetSockOpt<Val = usize>,
{
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    let mut sz = sock_opt.get(&sock)?;
    if sz < MAX_BUF_SIZE && sock_opt.set(&sock, &MAX_BUF_SIZE).is_ok() {
        sz = sock_opt.get(&sock)?;
    }
    Ok(sz)
}

/// FreeBSD will not clamp the requested size but rather will return an
/// error if the size requested exceeds the system limit. Thus a binary
/// search algorithm is employed to determine the maximum available size.
#[cfg(target_os = "freebsd")]
fn probe_max_udp_socket_buffer_size<T>(sock_opt: T) -> io::Result<usize>
where
    T: GetSockOpt<Val = usize> + SetSockOpt<Val = usize>,
{
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    let mut sz = sock_opt.get(&sock)?;
    #[allow(clippy::arithmetic_side_effects)]
    if sz < MAX_BUF_SIZE {
        let (mut lo, mut hi) = (sz + 1, MAX_BUF_SIZE);
        while lo <= hi {
            let mid = (lo + hi) / 2;
            if sock_opt.set(&sock, &mid).is_ok() {
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        sz = hi;
    }
    Ok(sz)
}

/// Find a port in the given range with a socket config that is available for both TCP and UDP
pub fn bind_common_in_range_with_config(
    ip_addr: IpAddr,
    range: PortRange,
    config: SocketConfiguration,
) -> io::Result<(u16, (UdpSocket, TcpListener))> {
    for port in range.0..range.1 {
        if let Ok((sock, listener)) = config.bind_udp_tcp(ip_addr, port.into()) {
            return Result::Ok((sock.local_addr().unwrap().port(), (sock, listener)));
        }
    }

    Err(io::Error::other(format!(
        "No available TCP/UDP ports in {range:?}"
    )))
}

pub fn bind_in_range_with_config(
    ip_addr: IpAddr,
    range: PortRange,
    config: SocketConfiguration,
) -> io::Result<(u16, UdpSocket)> {
    let sock = config.bind_udp(ip_addr, range.into())?;
    let port = sock.local_addr()?.port();
    Ok((port, sock))
}

/// binds num sockets to the same port in a range with config
pub fn multi_bind_in_range_with_config(
    ip_addr: IpAddr,
    range: PortRange,
    config: SocketConfiguration,
    num: usize,
) -> io::Result<(u16, Vec<UdpSocket>)> {
    let sockets = config.multi_bind_udp(ip_addr, range.into(), num)?;
    let port = sockets
        .first()
        .and_then(|sock| sock.local_addr().ok())
        .map_or(0, |addr| addr.port());
    Ok((port, sockets))
}

pub fn bind_to(ip_addr: IpAddr, port: u16) -> io::Result<UdpSocket> {
    SocketConfiguration::default().bind_udp(ip_addr, port.into())
}

#[cfg(feature = "dev-context-only-utils")]
pub async fn bind_to_async(ip_addr: IpAddr, port: u16) -> io::Result<TokioUdpSocket> {
    let socket = SocketConfiguration::default()
        .set_non_blocking(true)
        .bind_udp(ip_addr, port.into())?;
    TokioUdpSocket::from_std(socket)
}

#[cfg(feature = "dev-context-only-utils")]
pub async fn bind_to_localhost_async() -> io::Result<TokioUdpSocket> {
    let port = unique_port_range_for_tests(1).start;
    bind_to_async(IpAddr::V4(Ipv4Addr::LOCALHOST), port).await
}

pub fn bind_to_with_config(
    ip_addr: IpAddr,
    port: u16,
    config: SocketConfiguration,
) -> io::Result<UdpSocket> {
    config.bind_udp(ip_addr, port.into())
}

/// binds both a UdpSocket and a TcpListener on the same port
pub fn bind_common_with_config(
    ip_addr: IpAddr,
    port: u16,
    config: SocketConfiguration,
) -> io::Result<(UdpSocket, TcpListener)> {
    config.bind_udp_tcp(ip_addr, port.into())
}

pub fn bind_more_with_config(
    socket: UdpSocket,
    num: usize,
    config: SocketConfiguration,
) -> io::Result<Vec<UdpSocket>> {
    config.bind_udp_reuse(socket, num)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            DEFAULT_IP_ECHO_SERVER_THREADS, MAX_PORT_VERIFY_THREADS, PortRange, bind_in_range,
            get_cluster_shred_version, get_public_ip_addr_with_binding, ip_echo_client,
            ip_echo_server, parse_host,
            sockets::{localhost_port_range_for_tests, unique_port_range_for_tests},
            verify_all_reachable_tcp, verify_all_reachable_udp,
        },
        itertools::Itertools,
        std::{net::Ipv4Addr, time::Duration},
        tokio::runtime::Runtime,
    };

    fn runtime() -> Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Can not create a runtime")
    }

    #[test]
    fn test_port_spec() {
        assert_eq!(PortSpec::default(), PortSpec::new(0, 0));
        assert_eq!(PortSpec::single(123), PortSpec::new(123, 1));
        assert_eq!(PortSpec::range(123, 124), PortSpec::new(123, 2));

        let s = PortSpec::default();
        assert_eq!(s.iter().next(), None);
        assert_eq!(s.into_iter().next(), None);

        let s = PortSpec::new(1, 0);
        assert_eq!(s.iter().next(), None);
        assert_eq!(s.into_iter().next(), None);

        let s = PortSpec::single(123);
        let mut i = s.into_iter();
        assert_eq!(i.next(), Some(123));
        assert_eq!(i.next(), None);

        let s = PortSpec::range(123, 125);
        let mut i = s.into_iter();
        assert_eq!(i.next(), Some(123));
        assert_eq!(i.next(), Some(124));
        assert_eq!(i.next(), Some(125));
        assert_eq!(i.next(), None);

        let s = PortSpec::new(0, 4);
        let mut i = s.into_iter();
        assert_eq!(i.next(), Some(0));
        assert_eq!(i.next(), Some(0));
        assert_eq!(i.next(), Some(0));
        assert_eq!(i.next(), Some(0));
        assert_eq!(i.next(), None);

        let s = PortSpec::new(65534, 4);
        let mut i = s.into_iter();
        assert_eq!(i.next(), Some(65534));
        assert_eq!(i.next(), Some(65535));
        assert_eq!(i.next(), None);
        assert_eq!(i.next(), None);
        assert_eq!(i.next(), None);

        assert_eq!(PortSpec::new(123, 1), 123u16.into());
        assert_eq!(PortSpec::new(123, 3), PortRange::from((123, 126)).into());
    }

    #[test]
    fn test_bind() {
        let (pr_s, pr_e) = localhost_port_range_for_tests();
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let config = SocketConfiguration::default();
        let s = bind_in_range(ip_addr, (pr_s, pr_e)).unwrap();
        assert_eq!(s.0, pr_s, "bind_in_range should use first available port");
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let x = bind_to_with_config(ip_addr, pr_s + 1, config).unwrap();
        let y = bind_more_with_config(x, 2, config).unwrap();
        assert_eq!(
            y[0].local_addr().unwrap().port(),
            y[1].local_addr().unwrap().port()
        );
        bind_to_with_config(ip_addr, pr_s, SocketConfiguration::default()).unwrap_err();
        bind_in_range(ip_addr, (pr_s, pr_s + 2)).unwrap_err();

        let (port, v) =
            multi_bind_in_range_with_config(ip_addr, (pr_s + 5, pr_e), config, 10).unwrap();
        for sock in &v {
            assert_eq!(port, sock.local_addr().unwrap().port());
        }
    }

    #[test]
    fn test_bind_with_any_port() {
        let x = bind_to_localhost_unique().unwrap();
        let y = bind_to_localhost_unique().unwrap();
        assert_ne!(
            x.local_addr().unwrap().port(),
            y.local_addr().unwrap().port()
        );
    }

    #[test]
    fn test_bind_in_range_nil() {
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let range = unique_port_range_for_tests(2);
        bind_in_range(ip_addr, (range.end, range.end)).unwrap_err();
        bind_in_range(ip_addr, (range.end, range.start)).unwrap_err();
    }

    #[test]
    fn test_bind_on_top() {
        let config = SocketConfiguration::default();
        let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let port_range = localhost_port_range_for_tests();
        let (_p, s) = bind_in_range_with_config(localhost, port_range, config).unwrap();
        let _socks = bind_more_with_config(s, 8, config).unwrap();

        let _socks2 = multi_bind_in_range_with_config(localhost, port_range, config, 8).unwrap();
    }

    #[test]
    fn test_bind_common_in_range() {
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let range = unique_port_range_for_tests(5);
        let config = SocketConfiguration::default();
        let (port, _sockets) =
            bind_common_in_range_with_config(ip_addr, (range.start, range.end), config).unwrap();
        assert!(range.contains(&port));
        bind_common_in_range_with_config(ip_addr, (port, port + 1), config).unwrap_err();
    }

    #[test]
    fn test_get_public_ip_addr_none() {
        agave_logger::setup();
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (pr_s, pr_e) = localhost_port_range_for_tests();
        let config = SocketConfiguration::default();
        let (_server_port, (server_udp_socket, server_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, (pr_s, pr_e), config).unwrap();

        let _runtime = ip_echo_server(
            server_tcp_listener,
            DEFAULT_IP_ECHO_SERVER_THREADS,
            /*shred_version=*/ Some(42),
        );

        let server_ip_echo_addr = server_udp_socket.local_addr().unwrap();
        assert_eq!(
            get_public_ip_addr_with_binding(
                &server_ip_echo_addr,
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            )
            .unwrap(),
            parse_host("127.0.0.1").unwrap(),
        );
        assert_eq!(get_cluster_shred_version(&server_ip_echo_addr).unwrap(), 42);
        assert!(verify_all_reachable_tcp(&server_ip_echo_addr, vec![],));
        assert!(verify_all_reachable_udp(&server_ip_echo_addr, &[],));
    }

    #[test]
    fn test_get_public_ip_addr_reachable() {
        agave_logger::setup();
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let port_range = localhost_port_range_for_tests();
        let config = SocketConfiguration::default();
        let (_server_port, (server_udp_socket, server_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, port_range, config).unwrap();
        let (_client_port, (client_udp_socket, client_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, port_range, config).unwrap();

        let _runtime = ip_echo_server(
            server_tcp_listener,
            DEFAULT_IP_ECHO_SERVER_THREADS,
            /*shred_version=*/ Some(65535),
        );

        let ip_echo_server_addr = server_udp_socket.local_addr().unwrap();
        assert_eq!(
            get_public_ip_addr_with_binding(
                &ip_echo_server_addr,
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            )
            .unwrap(),
            parse_host("127.0.0.1").unwrap(),
        );
        assert_eq!(
            get_cluster_shred_version(&ip_echo_server_addr).unwrap(),
            65535
        );
        assert!(verify_all_reachable_tcp(
            &ip_echo_server_addr,
            vec![client_tcp_listener],
        ));
        assert!(verify_all_reachable_udp(
            &ip_echo_server_addr,
            &[&client_udp_socket],
        ));
    }

    #[test]
    fn test_verify_ports_tcp_unreachable() {
        agave_logger::setup();
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let port_range = localhost_port_range_for_tests();
        let config = SocketConfiguration::default();
        let (_server_port, (server_udp_socket, _server_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, port_range, config).unwrap();

        // make the socket unreachable by not running the ip echo server!
        let server_ip_echo_addr = server_udp_socket.local_addr().unwrap();

        let (_, (_client_udp_socket, client_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, port_range, config).unwrap();

        let rt = runtime();
        assert!(!rt.block_on(ip_echo_client::verify_all_reachable_tcp(
            server_ip_echo_addr,
            vec![client_tcp_listener],
            Duration::from_secs(2),
        )));
    }

    #[test]
    fn test_verify_ports_udp_unreachable() {
        agave_logger::setup();
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let port_range = unique_port_range_for_tests(2);
        let config = SocketConfiguration::default();
        let (_server_port, (server_udp_socket, _server_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, (port_range.start, port_range.end), config)
                .unwrap();

        // make the socket unreachable by not running the ip echo server!
        let server_ip_echo_addr = server_udp_socket.local_addr().unwrap();

        let (_correct_client_port, (client_udp_socket, _client_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, (port_range.start, port_range.end), config)
                .unwrap();

        let rt = runtime();
        assert!(!rt.block_on(ip_echo_client::verify_all_reachable_udp(
            server_ip_echo_addr,
            &[&client_udp_socket],
            Duration::from_secs(2),
            3,
        )));
    }

    #[test]
    fn test_verify_many_ports_reachable() {
        agave_logger::setup();
        let ip_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let config = SocketConfiguration::default();
        let mut tcp_listeners = vec![];
        let mut udp_sockets = vec![];

        let port_range = unique_port_range_for_tests(1);
        let (_server_port, (_, server_tcp_listener)) =
            bind_common_in_range_with_config(ip_addr, (port_range.start, port_range.end), config)
                .unwrap();
        for _ in 0..MAX_PORT_VERIFY_THREADS * 2 {
            let port_range = unique_port_range_for_tests(1);
            let (_client_port, (client_udp_socket, client_tcp_listener)) =
                bind_common_in_range_with_config(
                    ip_addr,
                    (port_range.start, port_range.end),
                    config,
                )
                .unwrap();
            tcp_listeners.push(client_tcp_listener);
            udp_sockets.push(client_udp_socket);
        }

        let ip_echo_server_addr = server_tcp_listener.local_addr().unwrap();

        let _runtime = ip_echo_server(
            server_tcp_listener,
            DEFAULT_IP_ECHO_SERVER_THREADS,
            Some(65535),
        );

        assert_eq!(
            get_public_ip_addr_with_binding(
                &ip_echo_server_addr,
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            )
            .unwrap(),
            parse_host("127.0.0.1").unwrap(),
        );

        let socket_refs = udp_sockets.iter().collect_vec();
        assert!(verify_all_reachable_tcp(
            &ip_echo_server_addr,
            tcp_listeners,
        ));
        assert!(verify_all_reachable_udp(&ip_echo_server_addr, &socket_refs));
    }
}
