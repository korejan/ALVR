use super::{BINCODE_CONFIG, CONTROL_PORT, LOCAL_IP, Ldc, serialized_size};
use alvr_common::prelude::*;
use bytes::{BufMut, Bytes, BytesMut};
use futures::{
    SinkExt, Stream, StreamExt,
    stream::{SplitSink, SplitStream},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{future::Future, io, marker::PhantomData, net::IpAddr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{self, Instant},
};
use tokio_util::codec::Framed;

pub struct ControlBuffer<T> {
    inner: Bytes,
    _phantom: PhantomData<T>,
}

/// Reusable buffer for control packets (no stream framing).
/// Use `encoded()` for constant packets, `encode()` for variable packets.
pub struct ControlBufferMut<T> {
    inner: BytesMut,
    _phantom: PhantomData<T>,
}

impl<T: Serialize + Default> ControlBufferMut<T> {
    #[inline(always)]
    pub fn new() -> StrResult<Self> {
        let capacity = serialized_size(&T::default())?;
        Ok(Self {
            inner: BytesMut::with_capacity(capacity),
            _phantom: PhantomData,
        })
    }
}

impl<T: Serialize> ControlBufferMut<T> {
    /// Create a pre-encoded buffer for constant packets.
    /// Can be sent multiple times without re-encoding.
    #[inline(always)]
    pub fn encoded(packet: &T) -> StrResult<Self> {
        let capacity = serialized_size(packet)?;
        let mut buffer = Self {
            inner: BytesMut::with_capacity(capacity),
            _phantom: PhantomData,
        };
        buffer.encode(packet)?;
        Ok(buffer)
    }

    /// Encode packet into buffer (clears first).
    /// Call before each send for variable packets.
    #[inline(always)]
    pub fn encode(&mut self, packet: &T) -> StrResult {
        self.inner.clear();
        trace_err!(bincode::serde::encode_into_std_write(
            packet,
            &mut (&mut self.inner).writer(),
            BINCODE_CONFIG
        ))?;
        Ok(())
    }
}

impl<T: Serialize> ControlBuffer<T> {
    #[inline(always)]
    pub fn encoded(packet: &T) -> StrResult<Self> {
        let ctrl_buf = ControlBufferMut::encoded(packet)?;
        Ok(Self {
            inner: ctrl_buf.inner.freeze(),
            _phantom: PhantomData,
        })
    }
}

async fn recv_packet<T: DeserializeOwned>(
    socket: &mut (impl Stream<Item = io::Result<BytesMut>> + Unpin),
) -> StrResult<T> {
    let packet_bytes = trace_err!(trace_none!(socket.next().await)?)?;
    let (packet, _) = trace_err!(bincode::serde::decode_from_slice(
        &packet_bytes,
        BINCODE_CONFIG
    ))?;
    Ok(packet)
}

async fn with_timeout<T>(
    timeout: Duration,
    recv: impl Future<Output = StrResult<T>>,
) -> StrResult<T> {
    time::timeout(timeout, recv)
        .await
        .unwrap_or_else(|_| fmt_e!("Nothing received for {} seconds", timeout.as_secs()))
}

pub struct ControlSocketSender<T> {
    inner: SplitSink<Framed<TcpStream, Ldc>, Bytes>,
    _phantom: PhantomData<T>,
}

impl<S: Serialize> ControlSocketSender<S> {
    #[inline(always)]
    pub async fn send(&mut self, packet: &S) -> StrResult {
        let packet_types = ControlBuffer::<S>::encoded(packet)?;
        self.send_buffer(&packet_types).await
    }

    #[inline(always)]
    pub async fn send_buffer(&mut self, buffer: &ControlBuffer<S>) -> StrResult {
        trace_err!(self.inner.send(buffer.inner.clone()).await)
    }

    /// Send using a reusable buffer - does NOT consume the buffer.
    /// Buffer data is preserved after send, ready for next `encode()` or re-send.
    #[inline]
    pub async fn send_buffer_mut(&mut self, buffer: &mut ControlBufferMut<S>) -> StrResult {
        let bytes = std::mem::take(&mut buffer.inner).freeze();
        let result = self.inner.send(bytes.clone()).await;
        // Takes the buffer back. Only copies after a failed send, which can leave `bytes` shared.
        buffer.inner = bytes.into();
        trace_err!(result)
    }
}

pub struct ControlSocketReceiver<T> {
    inner: SplitStream<Framed<TcpStream, Ldc>>,
    _phantom: PhantomData<T>,
}

impl<R: DeserializeOwned> ControlSocketReceiver<R> {
    #[inline]
    pub async fn recv(&mut self) -> StrResult<R> {
        recv_packet(&mut self.inner).await
    }

    /// Like `recv`, but a peer that stays silent for `timeout` is an error.
    pub async fn recv_timeout(&mut self, timeout: Duration) -> StrResult<R> {
        with_timeout(timeout, self.recv()).await
    }

    /// Like `recv_timeout`, but waits up to 3 times as long while `heard`, the count of packets on
    /// the stream, goes up: after an outage TCP can stay silent for much longer than UDP.
    pub async fn recv_while_heard(
        &mut self,
        timeout: Duration,
        heard: impl Fn() -> u64,
    ) -> StrResult<R> {
        let start = Instant::now();
        let silence = async {
            let mut silent_since = start;
            let mut last_heard = heard();
            while silent_since.elapsed() < timeout {
                time::sleep(timeout / 20).await;
                let now_heard = heard();
                if now_heard != last_heard {
                    last_heard = now_heard;
                    silent_since = Instant::now();
                }
            }
        };
        tokio::select! {
            biased; // a packet that is already here counts, even if this runs late
            result = self.recv() => return result,
            () = silence => {}
            () = time::sleep(3 * timeout) => {}
        }
        fmt_e!(
            "No control packet received for {} seconds",
            start.elapsed().as_secs()
        )
    }
}

// Proto-control-socket that can send and receive any packet. After the split, only the packets of
// the specified types can be exchanged
pub struct ProtoControlSocket {
    inner: Framed<TcpStream, Ldc>,
}

pub enum PeerType {
    AnyClient(Vec<IpAddr>),
    Server,
}

impl ProtoControlSocket {
    pub async fn connect_to(peer: PeerType) -> StrResult<(Self, IpAddr)> {
        let socket = match peer {
            PeerType::AnyClient(ips) => {
                let client_addresses = ips
                    .iter()
                    .map(|&ip| (ip, CONTROL_PORT).into())
                    .collect::<Vec<_>>();
                trace_err!(TcpStream::connect(client_addresses.as_slice()).await)?
            }
            PeerType::Server => {
                let listener = trace_err!(TcpListener::bind((LOCAL_IP, CONTROL_PORT)).await)?;
                let (socket, _) = trace_err!(listener.accept().await)?;
                socket
            }
        };

        trace_err!(socket.set_nodelay(true))?;
        let peer_ip = trace_err!(socket.peer_addr())?.ip();
        let socket = Framed::new(socket, Ldc::new());

        Ok((Self { inner: socket }, peer_ip))
    }

    // True if both ends of the connection are on the same host. Loopback is checked separately
    // because connecting to eg. 127.0.0.2 still uses 127.0.0.1 as the local address
    pub fn is_peer_on_same_host(&self) -> StrResult<bool> {
        let socket = self.inner.get_ref();
        let local_ip = trace_err!(socket.local_addr())?.ip();
        let peer_ip = trace_err!(socket.peer_addr())?.ip();
        Ok(local_ip == peer_ip || (local_ip.is_loopback() && peer_ip.is_loopback()))
    }

    #[inline(always)]
    pub async fn send<S: Serialize>(&mut self, packet: &S) -> StrResult {
        let packet_bytes = ControlBuffer::<S>::encoded(packet)?;
        self.send_buffer(&packet_bytes).await
    }

    #[inline(always)]
    pub async fn send_buffer<S: Serialize>(&mut self, buffer: &ControlBuffer<S>) -> StrResult {
        trace_err!(self.inner.send(buffer.inner.clone()).await)
    }

    /// Send using a reusable buffer - does NOT consume the buffer.
    /// Buffer data is preserved after send, ready for next `encode()` or re-send.
    #[inline]
    pub async fn send_buffer_mut<S: Serialize>(
        &mut self,
        buffer: &mut ControlBufferMut<S>,
    ) -> StrResult {
        let bytes = std::mem::take(&mut buffer.inner).freeze();
        let result = self.inner.send(bytes.clone()).await;
        buffer.inner = bytes.into();
        trace_err!(result)
    }

    #[inline]
    pub async fn recv<R: DeserializeOwned>(&mut self) -> StrResult<R> {
        recv_packet(&mut self.inner).await
    }

    /// Like `recv`, but a peer that stays silent for `timeout` is an error.
    pub async fn recv_timeout<R: DeserializeOwned>(&mut self, timeout: Duration) -> StrResult<R> {
        with_timeout(timeout, self.recv()).await
    }

    #[inline]
    pub fn split<S: Serialize, R: DeserializeOwned>(
        self,
    ) -> (ControlSocketSender<S>, ControlSocketReceiver<R>) {
        let (sender, receiver) = self.inner.split();

        (
            ControlSocketSender {
                inner: sender,
                _phantom: PhantomData,
            },
            ControlSocketReceiver {
                inner: receiver,
                _phantom: PhantomData,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = crate::CONTROL_SILENCE_TIMEOUT;

    async fn connected_pair() -> (ControlSocketSender<u32>, ControlSocketReceiver<u32>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let connect = TcpStream::connect(listener.local_addr().unwrap());
        let (sending, receiving) = tokio::join!(connect, listener.accept());
        let socket = |inner| ProtoControlSocket {
            inner: Framed::new(inner, Ldc::new()),
        };
        let (sender, _) = socket(sending.unwrap()).split::<u32, u32>();
        let (_, receiver) = socket(receiving.unwrap().0).split::<u32, u32>();
        (sender, receiver)
    }

    // How long until a silent peer counts as gone, if packets arrive on the stream for `heard_for`?
    async fn gone_after(heard_for: Duration) -> Duration {
        let (_sender, mut receiver) = connected_pair().await;
        let start = Instant::now();
        let heard = || start.elapsed().min(heard_for).as_millis() as u64;
        assert!(receiver.recv_while_heard(TIMEOUT, heard).await.is_err());
        start.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn silence_counts_from_when_the_peer_was_last_heard() {
        assert_eq!(gone_after(Duration::ZERO).await, TIMEOUT);
        assert_eq!(gone_after(TIMEOUT / 2).await, TIMEOUT * 3 / 2);
        // The stream goes on, but the control socket is dead.
        assert_eq!(gone_after(Duration::MAX).await, TIMEOUT * 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_packet_is_received_while_the_peer_is_heard() {
        let (mut sender, mut receiver) = connected_pair().await;
        let send = async {
            time::sleep(TIMEOUT * 2).await;
            sender.send(&7).await.unwrap();
        };
        let start = Instant::now();
        let recv = receiver.recv_while_heard(TIMEOUT, || start.elapsed().as_millis() as u64);
        assert_eq!(tokio::join!(recv, send).0, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn the_limit_is_kept_when_checks_run_late() {
        let (mut sender, mut receiver) = connected_pair().await;
        let start = Instant::now();
        let recv = receiver.recv_while_heard(TIMEOUT, || start.elapsed().as_millis() as u64);
        let send = async {
            for _ in 0..59 {
                time::advance(TIMEOUT / 20 + Duration::from_millis(8)).await;
                tokio::task::yield_now().await; // to the check
            }
            time::advance(Duration::from_millis(200)).await;
            assert!(start.elapsed() > TIMEOUT * 3);
            sender.send(&7).await.unwrap();
        };
        assert!(tokio::join!(recv, send).0.is_err());
    }
}
