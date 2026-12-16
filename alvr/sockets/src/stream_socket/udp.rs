// Both UDP flavours, as fixed by their wire protocols: plain UDP puts a 4 byte big-endian length
// before each packet; throttled UDP has none, paces its sends and connects the socket to the peer.

use super::{LENGTH_PREFIX_SIZE, Occurrences, PacketQueues, ReceiveLog, throttled_udp::Throttle};
use crate::LOCAL_IP;
use alvr_common::prelude::*;
use alvr_session::SocketBufferSize;
use bytes::{Buf, BytesMut};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::net::UdpSocket;

// Largest payload of a UDP datagram over IPv4 (65535 - 20 byte IP header - 8 byte UDP header).
const MAX_DATAGRAM_PAYLOAD: usize = 65_507;

// Free room before each receive, so no datagram is cut short (MAX_DATAGRAM_PAYLOAD rounded up).
const MAX_DATAGRAM_SIZE: usize = 64 * 1024;
// Packets are received into blocks this big, each reused in place once all its packets are dropped.
const RECEIVE_BLOCK_SIZE: usize = 3 * MAX_DATAGRAM_SIZE;

pub struct UdpStreamSendSocket {
    socket: Arc<UdpSocket>,
    peer_addr: SocketAddr,
    length_prefixed: bool,
    throttle: Option<Throttle>,
    failed_sends: Occurrences,
}

impl UdpStreamSendSocket {
    /// Send one packet, starting with the length prefix (see `SenderBuffer`). One that cannot be
    /// sent is dropped, not retried, so it cannot hold back the packets after it.
    #[inline]
    pub async fn send(&self, packet: &[u8]) -> io::Result<()> {
        let datagram = if self.length_prefixed {
            packet
        } else {
            &packet[LENGTH_PREFIX_SIZE..]
        };

        // The OS refuses a larger one: it must not hold up the packets after it.
        if let Some(throttle) = &self.throttle
            && datagram.len() <= MAX_DATAGRAM_PAYLOAD
        {
            throttle.wait_for(datagram.len()).await;
        }

        let result = if self.length_prefixed {
            self.socket.send_to(datagram, self.peer_addr).await
        } else {
            self.socket.send(datagram).await // connected to the peer, see `connect`
        };
        result.inspect_err(|e| self.failed(e))?;
        Ok(())
    }

    // Logged sparsely: to a gone peer every other send is refused, so failures come at packet rate.
    #[cold]
    fn failed(&self, error: &io::Error) {
        if let Some(count) = self.failed_sends.next() {
            warn!("Dropped a stream packet, sending failed: {error} ({count} so far)");
        }
    }
}

pub struct UdpStreamReceiveSocket {
    socket: Arc<UdpSocket>,
    peer_addr: SocketAddr,
    length_prefixed: bool,
}

// Create tokio socket, convert to socket2, apply settings, convert back to tokio. This is done to
// let tokio set all the internal parameters it needs from the start.
pub async fn bind(
    port: u16,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> StrResult<UdpSocket> {
    let socket = UdpSocket::bind((LOCAL_IP, port)).await.map_err(err!())?;
    let socket = socket2::Socket::from(socket.into_std().map_err(err!())?);

    super::apply_socket_options(&socket, send_buffer_bytes, recv_buffer_bytes);

    UdpSocket::from_std(socket.into()).map_err(err!())
}

/// Split a bound socket into a stream to `peer_ip:port`. Throttled UDP (not `length_prefixed`)
/// connects it, so the OS drops packets from other senders; for plain UDP the receive loop does.
pub async fn connect(
    socket: UdpSocket,
    peer_ip: IpAddr,
    port: u16,
    length_prefixed: bool,
    throttle: Option<Throttle>,
) -> StrResult<(UdpStreamSendSocket, UdpStreamReceiveSocket)> {
    let peer_addr: SocketAddr = (peer_ip, port).into();
    if !length_prefixed {
        trace_err!(socket.connect(peer_addr).await)?;
    }
    let socket = Arc::new(socket);

    Ok((
        UdpStreamSendSocket {
            socket: Arc::clone(&socket),
            peer_addr,
            length_prefixed,
            throttle,
            failed_sends: Occurrences::default(),
        },
        UdpStreamReceiveSocket {
            socket,
            peer_addr,
            length_prefixed,
        },
    ))
}

// A packet we sent was turned away (Linux reports it on connected sockets, Windows on any). It says
// nothing about the packets that do arrive, so receiving goes on.
fn is_send_refusal(error: &io::Error) -> bool {
    // Other errors that Linux makes of ICMP replies. EMSGSIZE: too big for a hop's MTU, which the
    // kernel has noted for the next packets.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(
        libc::EMSGSIZE | libc::EPROTO | libc::ENOPROTOOPT | libc::EHOSTDOWN | libc::ENONET,
    ) = error.raw_os_error()
    {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(10052) {
        return true; // WSAENETRESET: a packet we sent ran out of hops.
    }
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
    )
}

pub async fn receive_loop(
    socket: UdpStreamReceiveSocket,
    packet_queues: &PacketQueues,
) -> StrResult {
    let mut buffer = BytesMut::new();
    let log = ReceiveLog::default();

    loop {
        // The buffer is empty here. All of its capacity is free.
        if buffer.capacity() < MAX_DATAGRAM_SIZE {
            buffer.reserve(RECEIVE_BLOCK_SIZE);
        }

        let (size, address) = match socket.socket.recv_buf_from(&mut buffer).await {
            Ok(received) => received,
            Err(e) if is_send_refusal(&e) => continue,
            Err(e) => return fmt_e!("Stream socket receive failed: {e}"),
        };

        // Drop datagrams from another device or that are not a whole packet, emptying the buffer.
        if address != socket.peer_addr {
            buffer.clear();
            continue;
        }
        if socket.length_prefixed
            && (size < LENGTH_PREFIX_SIZE || buffer.get_u32() as usize != size - LENGTH_PREFIX_SIZE)
        {
            log.malformed(size);
            buffer.clear();
            continue;
        }

        let packet = buffer.split();
        super::dispatch(packet_queues, packet, &log)?;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    // All errors that an ICMP reply can cause (icmp_err_convert and __udp4_lib_err in the kernel).
    // A socket that is gone must still end the receive loop.
    #[test]
    fn only_refused_packets_are_ignored() {
        for refusal in [
            libc::ECONNREFUSED,
            libc::EHOSTUNREACH,
            libc::ENETUNREACH,
            libc::EMSGSIZE,
            libc::EPROTO,
            libc::ENOPROTOOPT,
            libc::EHOSTDOWN,
            libc::ENONET,
        ] {
            let error = io::Error::from_raw_os_error(refusal);
            assert!(is_send_refusal(&error), "{error}");
        }
        // Android aborts a socket when its network goes away.
        for fatal in [libc::ECONNABORTED, libc::EBADF, libc::ENOTCONN] {
            let error = io::Error::from_raw_os_error(fatal);
            assert!(!is_send_refusal(&error), "{error}");
        }
    }
}
