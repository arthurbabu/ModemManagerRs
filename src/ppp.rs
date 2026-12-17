//! Second, lower-level networking path: dial the modem into PPP data mode
//! and run a full [`embassy_net::Stack`] over it, instead of the modem's own
//! AT-command-driven socket engine ([`crate::tcp`]). Gives real DNS, UDP, and
//! concurrent TCP sockets usable by any `embedded-nal-async`/
//! `embedded_io_async` consumer. Written once, generic over both runtimes
//! (`std` and `embassy`), same as the rest of the driver.
//!
//! # Flow
//! 1. Bring the modem up and dial as usual: [`crate::cellular::QuectelBG9X::new`],
//!    `set_context_configuration`, `network_attach`, then
//!    [`crate::cellular::QuectelBG9X::dial_ppp`].
//! 2. Reclaim the raw serial halves. Wrap the writer in [`Reclaimable`]
//!    *before* constructing the `atat::asynch::Client` you pass to
//!    `QuectelBG9X::new`, so you can `.take()` it back out via
//!    [`crate::cellular::QuectelBG9X::client_mut`] once dialing succeeds. The
//!    reader must be pumped by your own cancellable loop while in AT mode --
//!    **not** `atat::AtatIngress::read_from`, which is `-> !` and never
//!    returns, so its owned reader can never be reclaimed. See
//!    `examples/linux_simple/src/bin/ppp_https.rs` for the full pattern.
//! 3. Combine the reclaimed halves with [`Duplex`] and hand them, plus a
//!    [`PppResources`], to [`new_stack`].
//! 4. Spawn the two returned background futures (the PPP runner's `run()`
//!    and the network stack's own `run()`; both are non-terminating), then
//!    use the returned [`embassy_net::Stack`] like any other --
//!    `Stack::dns_query`, [`embassy_net::tcp::TcpSocket`], and
//!    `embedded-tls` for a TLS-secured socket.
//!
//! # TLS certificate verification
//! `embedded-tls`'s CA-chain verifier (`embedded_tls::webpki::CertVerifier`)
//! is std-only upstream. Both runtimes get the same `embedded-tls` transport
//! here; only `std` gets automatic, verified server-certificate checking out
//! of the box (wired in by this crate's `std` feature). An `embassy`/no_std
//! caller must supply their own `embedded_tls::CryptoProvider` (e.g.
//! `embedded_tls::UnsecureProvider` for an encrypted-but-unverified
//! connection, or a custom verifier) -- this module doesn't attempt to work
//! around that upstream limitation.
//!
//! # Known limitation: bytes lost in the AT-to-PPP handoff
//! If the modem's first read after `\r\nCONNECT\r\n` contains both that
//! terminator *and* the start of the peer's first LCP frame in the same
//! chunk, those leading PPP bytes are consumed into atat's internal ingress
//! buffer and are not recoverable before the handoff to [`Duplex`]. PPP's LCP
//! layer retransmits its Configure-Request on timeout, so this is self
//! healing in practice and not worth adding complexity to eliminate.
//!
//! # One-way trip
//! There is no API here (or on [`crate::cellular::QuectelBG9X::dial_ppp`]) to
//! escape back to AT command mode once dialed. Real hardware supports that
//! via a `+++` guard sequence, but wiring it back up is out of scope.

use embedded_io_async::{BufRead, ErrorType, Read, Write};

/// Wraps a writer so it can be reclaimed (taken back out) once AT-command use
/// of it is done.
///
/// Wrap the real serial writer in this *before* constructing
/// `atat::asynch::Client::new(...)`, so that after
/// [`crate::cellular::QuectelBG9X::dial_ppp`] succeeds you can call
/// `modem.client_mut().inner().take()` to get the raw writer back for
/// [`Duplex`]. Using the writer through this wrapper (`write`/`flush`) after
/// `.take()` panics -- by that point the driver must not send any more AT
/// commands anyway (see the module docs).
pub struct Reclaimable<W> {
    inner: Option<W>,
}

impl<W> Reclaimable<W> {
    /// Wrap `inner` for later reclamation.
    pub fn new(inner: W) -> Self {
        Self { inner: Some(inner) }
    }

    /// Take the wrapped writer back out.
    ///
    /// Panics if already taken.
    pub fn take(&mut self) -> W {
        self.inner.take().expect("Reclaimable already taken")
    }

    /// Refill after [`Self::take`], so the same `Reclaimable` (and, in turn,
    /// the same `atat::asynch::Client` wrapping it) can be reused for
    /// another AT-command session with a freshly (re)opened writer, instead
    /// of reallocating the client's `'static` buffers each time -- see
    /// [`crate::cellular::QuectelBG9X::release`]'s docs.
    pub fn put(&mut self, inner: W) {
        self.inner = Some(inner);
    }

    fn inner_mut(&mut self) -> &mut W {
        self.inner
            .as_mut()
            .expect("Reclaimable already taken; no more AT commands can be sent on this writer")
    }
}

impl<W: ErrorType> ErrorType for Reclaimable<W> {
    type Error = W::Error;
}

impl<W: Write> Write for Reclaimable<W> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.inner_mut().write(buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner_mut().flush().await
    }
}

/// Combines a separately-owned, reclaimed read half and write half into one
/// [`embedded_io_async::BufRead`] + [`embedded_io_async::Write`] transport --
/// the shape `embassy_net_ppp::Runner::run` expects.
///
/// `R` and `W` must share the same `Error` type (true of the halves produced
/// by splitting one duplex serial port, e.g. `tokio::io::split` +
/// `embedded_io_adapters::tokio_1::FromTokio`, which always uses
/// `std::io::Error`). If your read/write halves have different error types,
/// map one to the other before combining.
pub struct Duplex<R, W> {
    r: R,
    w: W,
}

impl<R, W> Duplex<R, W> {
    pub fn new(r: R, w: W) -> Self {
        Self { r, w }
    }
}

impl<R: ErrorType, W: ErrorType<Error = R::Error>> ErrorType for Duplex<R, W> {
    type Error = R::Error;
}

impl<R: Read, W: ErrorType<Error = R::Error>> Read for Duplex<R, W> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.r.read(buf).await
    }
}

impl<R: BufRead, W: ErrorType<Error = R::Error>> BufRead for Duplex<R, W> {
    async fn fill_buf(&mut self) -> Result<&[u8], Self::Error> {
        self.r.fill_buf().await
    }

    fn consume(&mut self, amt: usize) {
        self.r.consume(amt)
    }
}

impl<R: ErrorType, W: Write<Error = R::Error>> Write for Duplex<R, W> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.w.write(buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.w.flush().await
    }
}

/// Buffer/socket resources for one PPP link, borrowed by [`new_stack`] for
/// the lifetime of the returned [`embassy_net::Stack`]. Hold this in a
/// `'static` (e.g. `StaticCell`).
///
/// `N_RX`/`N_TX` size `embassy-net-ppp`'s internal packet channel; `POOL_COUNT`
/// sizes how many packet buffers `embassy-net`'s `StaticPool` holds.
pub struct PppResources<const N_RX: usize = 4, const N_TX: usize = 4, const POOL_COUNT: usize = 8> {
    ppp_state: embassy_net_ppp::State<N_RX, N_TX>,
    stack_storage: embassy_net::StackStorage<'static>,
    device_slot: core::mem::MaybeUninit<embassy_net_ppp::Device<'static>>,
    pool: embassy_net::StaticPool<1514, POOL_COUNT>,
}

impl<const N_RX: usize, const N_TX: usize, const POOL_COUNT: usize>
    PppResources<N_RX, N_TX, POOL_COUNT>
{
    pub const fn new() -> Self {
        Self {
            ppp_state: embassy_net_ppp::State::new(),
            stack_storage: embassy_net::StackStorage::new(),
            device_slot: core::mem::MaybeUninit::uninit(),
            pool: embassy_net::StaticPool::new(),
        }
    }
}

impl<const N_RX: usize, const N_TX: usize, const POOL_COUNT: usize> Default
    for PppResources<N_RX, N_TX, POOL_COUNT>
{
    fn default() -> Self {
        Self::new()
    }
}

/// Build an `embassy_net::Stack` and PPP [`embassy_net::iface::Iface`] driven by a PPP link over `resources`.
///
/// Returns the `Stack` handle, the PPP `Iface` handle, and the two background runners
/// the caller must spawn as tasks:
/// - `ppp_runner.run(transport, ppp_config, on_ipv4_up)`, where `on_ipv4_up`
///   is typically `|status| apply_ppp_ipv4_status(iface, status)`;
/// - `net_runner.run()`.
///
/// Both are non-terminating (`-> !` / `Result<Infallible, _>` that only
/// resolves on link failure).
///
/// `seed` seeds TCP initial sequence numbers / ephemeral port selection --
/// any reasonably-random `u64` (the RNG used for TLS is a fine source).
pub fn new_stack<const N_RX: usize, const N_TX: usize, const POOL_COUNT: usize>(
    resources: &'static mut PppResources<N_RX, N_TX, POOL_COUNT>,
    seed: u64,
) -> (
    embassy_net::Stack<'static>,
    embassy_net::iface::Iface<'static>,
    embassy_net_ppp::Runner<'static>,
    embassy_net::Runner<'static>,
) {
    let (device, ppp_runner) = embassy_net_ppp::new(&mut resources.ppp_state);
    let (stack, net_runner) =
        embassy_net::Stack::new(&mut resources.stack_storage, &mut resources.pool, seed);
    let device_ref = resources.device_slot.write(device);
    let iface = stack
        .add_iface_borrowed(device_ref)
        .expect("fresh Stack always has room for one PPP interface");
    (stack, iface, ppp_runner, net_runner)
}

/// Apply the `Ipv4Status` delivered by `embassy_net_ppp::Runner::run`'s
/// `on_ipv4_up` callback (once IPCP negotiation completes) onto `iface` and its `Stack`.
///
/// PPP is an IP-medium point-to-point link without ARP, so assigning prefix `/0`
/// routes all IPv4 destinations directly out of `iface` even when the cellular peer
/// omits `peer_address` during IPCP.
pub fn apply_ppp_ipv4_status(
    iface: embassy_net::iface::Iface<'_>,
    status: embassy_net_ppp::Ipv4Status,
) {
    let Some(address) = status.address else {
        return;
    };
    let mut dns_servers = heapless::Vec::<embassy_net::wire::IpAddr, 3>::new();
    for dns in status.dns_servers.into_iter().flatten() {
        let _ = dns_servers.push(embassy_net::wire::IpAddr::V4(dns));
    }
    let _ = iface.set_ip_addrs([embassy_net::wire::IpCidr::new(address.into(), 0)]);
    if let Some(peer) = status.peer_address {
        let _ = iface
            .stack()
            .routes()
            .add_default_ipv4_route(peer, iface.handle());
    }
    iface.stack().set_dns_servers(&dns_servers);
}

/// Clear negotiated IPv4 address and default route when a PPP session drops or pauses.
pub fn clear_ppp_ipv4_status(iface: embassy_net::iface::Iface<'_>) {
    let _ = iface.set_ip_addrs([]);
    let _ = iface.stack().routes().remove_default_ipv4_route();
}
