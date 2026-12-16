// Note: for StreamSocket, the client uses a server socket, the server uses a client socket.
// This is because of certificate management. The server needs to trust a client and its certificate
//
// StreamSender and StreamReceiver endpoints allow for convenient conversion of the header to/from
// bytes while still handling the additional byte buffer with zero copies and extra allocations.

mod tcp;
mod throttled_udp;
mod udp;

use crate::{BINCODE_CONFIG, serialized_size};
use alvr_common::prelude::*;
use alvr_session::{SocketBufferSize, SocketProtocol};
use bytes::{Buf, BufMut, BytesMut};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    marker::PhantomData,
    net::IpAddr,
    ops::{Deref, DerefMut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use tcp::{TcpStreamReceiveSocket, TcpStreamSendSocket};
use throttled_udp::Throttle;
use tokio::{net, sync::mpsc};
use udp::{UdpStreamReceiveSocket, UdpStreamSendSocket};

// todo: when const_generics reaches stable, convert this to an enum
pub type StreamId = u16;

// Every packet of a stream starts with the stream id (u16) and the packet index (u32), both big
// endian. On plain UDP and TCP a big-endian u32 with the length of the packet comes before it.
const LENGTH_PREFIX_SIZE: usize = 4;
const STREAM_ID_SIZE: usize = 2;
const PACKET_INDEX_SIZE: usize = 4;
const PACKET_INDEX_OFFSET: usize = LENGTH_PREFIX_SIZE + STREAM_ID_SIZE;
// Everything in front of the header: length prefix, stream id and packet index.
const PACKET_PREFIX_SIZE: usize = PACKET_INDEX_OFFSET + PACKET_INDEX_SIZE;

const IPTOS_DSCP_EF: u32 = 0xb8;

// Packets a stream holds for a reader that has fallen behind; more are dropped (seen as packet
// loss) instead of growing without end. A safety valve: about half a second of video at 150 Mbps.
pub const MAX_QUEUED_PACKETS: usize = 8192;

// A packet that arrives this many places (or fewer) after its turn is taken as late or
// duplicated. Farther back than that, the sender must have started counting again.
const REORDER_WINDOW: u32 = 4096;

pub fn set_socket_buffers(
    socket: &socket2::Socket,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> StrResult {
    info!(
        "Initial socket buffer size: send: {}B, recv: {}B",
        socket.send_buffer_size().map_err(err!())?,
        socket.recv_buffer_size().map_err(err!())?
    );

    {
        let maybe_size = match send_buffer_bytes {
            SocketBufferSize::Default => None,
            SocketBufferSize::Maximum => Some(u32::MAX),
            SocketBufferSize::Custom(size) => Some(size),
        };

        if let Some(size) = maybe_size {
            if let Err(e) = socket.set_send_buffer_size(size as usize) {
                info!("Error setting socket send buffer: {e}");
            } else {
                info!(
                    "Set socket send buffer succeeded: {}",
                    socket.send_buffer_size().map_err(err!())?
                );
            }
        }
    }

    {
        let maybe_size = match recv_buffer_bytes {
            SocketBufferSize::Default => None,
            SocketBufferSize::Maximum => Some(u32::MAX),
            SocketBufferSize::Custom(size) => Some(size),
        };

        if let Some(size) = maybe_size {
            if let Err(e) = socket.set_recv_buffer_size(size as usize) {
                info!("Error setting socket recv buffer: {e}");
            } else {
                info!(
                    "Set socket recv buffer succeeded: {}",
                    socket.recv_buffer_size().map_err(err!())?
                );
            }
        }
    }

    Ok(())
}

// Not fatal: the stream works with the default buffer sizes and without the priority mark.
fn apply_socket_options(
    socket: &socket2::Socket,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) {
    if let Err(e) = set_socket_buffers(socket, send_buffer_bytes, recv_buffer_bytes) {
        warn!("Could not set the stream socket buffer sizes: {e}");
    }
    if let Err(e) = socket.set_tos_v4(IPTOS_DSCP_EF) {
        warn!("Could not set the priority mark (DSCP) on the stream socket: {e}");
    }
}

// Throttled UDP is the UDP socket with pacing and without the length prefix.
#[derive(Clone)]
enum StreamSendSocket {
    Udp(Arc<UdpStreamSendSocket>),
    Tcp(TcpStreamSendSocket),
}

enum StreamReceiveSocket {
    Udp(UdpStreamReceiveSocket),
    Tcp(TcpStreamReceiveSocket),
}

#[derive(Default)]
struct QueueState {
    // Packets sent to the queue and not taken out yet.
    queued: AtomicUsize,
    // A full queue turned packets away; the reader then discards the older packets still queued.
    overflowed: AtomicBool,
}

struct PacketQueue {
    sender: mpsc::UnboundedSender<BytesMut>,
    state: Arc<QueueState>,
}

type PacketQueues = Mutex<HashMap<StreamId, PacketQueue>>;

// Counts a recurring warning; only the 1st, 2nd, 4th, 8th... are logged, so the log cannot flood.
#[derive(Default)]
struct Occurrences(AtomicU64);

impl Occurrences {
    /// Count one more. Returns the count if this one should be logged.
    fn next(&self) -> Option<u64> {
        let count = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        count.is_power_of_two().then_some(count)
    }
}

#[derive(Default)]
struct ReceiveLog {
    malformed: Occurrences,
    overflowed: Occurrences,
}

impl ReceiveLog {
    #[cold]
    fn malformed(&self, size: usize) {
        if let Some(count) = self.malformed.next() {
            warn!("Dropped a malformed stream packet of {size} bytes ({count} so far)");
        }
    }

    #[cold]
    fn overflowed(&self, stream_id: StreamId) {
        if let Some(count) = self.overflowed.next() {
            warn!(
                "Stream {stream_id} is not being read fast enough: dropped a packet \
                ({count} so far)"
            );
        }
    }
}

// Hand a received packet (starting at the stream id) to the stream it belongs to. Packets that
// cannot belong to any stream are dropped: only a stream whose reader is gone is an error.
#[inline]
fn dispatch(packet_queues: &PacketQueues, mut packet: BytesMut, log: &ReceiveLog) -> StrResult {
    if packet.len() < STREAM_ID_SIZE + PACKET_INDEX_SIZE {
        log.malformed(packet.len());
        return Ok(());
    }

    let stream_id = packet.get_u16();
    if let Some(queue) = packet_queues.lock().unwrap().get(&stream_id) {
        if queue.state.queued.load(Ordering::Relaxed) >= MAX_QUEUED_PACKETS {
            queue.state.overflowed.store(true, Ordering::Relaxed);
            log.overflowed(stream_id);
            return Ok(());
        }
        queue.state.queued.fetch_add(1, Ordering::Relaxed);
        if queue.sender.send(packet).is_err() {
            return fmt_e!("The reader of stream {stream_id} is gone");
        }
    }

    Ok(())
}

pub struct SendBufferLock<'a> {
    header_bytes: &'a mut BytesMut,
    buffer_bytes: BytesMut,
}

impl Deref for SendBufferLock<'_> {
    type Target = BytesMut;
    #[inline(always)]
    fn deref(&self) -> &BytesMut {
        &self.buffer_bytes
    }
}

impl DerefMut for SendBufferLock<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut BytesMut {
        &mut self.buffer_bytes
    }
}

impl Drop for SendBufferLock<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        // the extra split is to avoid moving buffer_bytes
        self.header_bytes.unsplit(self.buffer_bytes.split())
    }
}

pub struct SenderBuffer<T> {
    // [length prefix][stream id][packet index][header][payload]. The prefix is filled in on send;
    // reserving it here lets every protocol send straight from this buffer.
    inner: BytesMut,
    stream_id: StreamId,
    offset: usize, // Position after header, used by get_mut() for backward compat
    _phantom: PhantomData<T>,
}

impl<T> SenderBuffer<T> {
    /// Get the editable payload portion of the buffer (header excluded).
    /// Used by legacy new_sender_buffer() callers.
    #[inline(always)]
    pub fn get_mut(&mut self) -> SendBufferLock<'_> {
        let buffer_bytes = self.inner.split_off(self.offset);
        SendBufferLock {
            header_bytes: &mut self.inner,
            buffer_bytes,
        }
    }

    /// Size of the packet (stream id, packet index, header and payload).
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.inner.len().saturating_sub(LENGTH_PREFIX_SIZE)
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.inner.capacity().saturating_sub(LENGTH_PREFIX_SIZE)
    }
}

impl<T: Serialize + Default> SenderBuffer<T> {
    /// Create a reusable buffer for packets with header + payload.
    /// Uses T::default() + serialized_size() to compute header capacity.
    #[inline(always)]
    pub fn new(stream_id: StreamId, max_payload_size: usize) -> StrResult<Self> {
        let header_size = serialized_size(&T::default())?;
        let capacity = PACKET_PREFIX_SIZE + header_size + max_payload_size;
        Ok(Self {
            inner: BytesMut::with_capacity(capacity),
            stream_id,
            offset: 0, // Will be set by encode()
            _phantom: PhantomData,
        })
    }
}

impl<T: Serialize> SenderBuffer<T> {
    /// Create a pre-encoded buffer for constant header-only packets.
    /// Can be sent multiple times without re-encoding - only packet_index changes.
    #[inline]
    pub fn encoded(stream_id: StreamId, max_payload_size: usize, header: &T) -> StrResult<Self> {
        let header_size = serialized_size(&header)?;
        let capacity = PACKET_PREFIX_SIZE + header_size + max_payload_size;
        let mut buffer = Self {
            inner: BytesMut::with_capacity(capacity),
            stream_id,
            offset: 0,
            _phantom: PhantomData,
        };
        buffer.encode(header)?;
        Ok(buffer)
    }

    /// Encode header into buffer, returns lock to payload portion for writing.
    /// Clears the buffer first, so this must be called before each send for variable headers.
    #[inline]
    pub fn encode(&mut self, header: &T) -> StrResult<SendBufferLock<'_>> {
        self.inner.clear();
        self.inner.put_u32(0); // length prefix placeholder
        self.inner.put_u16(self.stream_id);
        self.inner.put_u32(0); // packet_index placeholder

        // Use writer() to get a Write impl, encode directly into BytesMut
        trace_err!(bincode::serde::encode_into_std_write(
            header,
            &mut (&mut self.inner).writer(),
            BINCODE_CONFIG
        ))?;

        self.offset = self.inner.len();
        Ok(self.get_mut())
    }
}

// Fill in the two fields of a packet that are only known when it goes out.
#[inline(always)]
fn stamp_packet(
    stream_id: StreamId,
    next_packet_index: &mut u32,
    packet: &mut BytesMut,
) -> StrResult {
    if packet.len() < PACKET_PREFIX_SIZE {
        return fmt_e!("Stream {stream_id}: the packet was not encoded before sending");
    }

    let length = (packet.len() - LENGTH_PREFIX_SIZE) as u32;
    packet[..LENGTH_PREFIX_SIZE].copy_from_slice(&length.to_be_bytes());
    packet[PACKET_INDEX_OFFSET..PACKET_PREFIX_SIZE]
        .copy_from_slice(&next_packet_index.to_be_bytes());
    *next_packet_index = next_packet_index.wrapping_add(1);

    Ok(())
}

pub struct StreamSender<T> {
    stream_id: StreamId,
    socket: StreamSendSocket,
    // The index wraps around after 2^32 packets; the receiver follows it across the wrap.
    next_packet_index: u32,
    _phantom: PhantomData<T>,
}

impl<T> StreamSender<T> {
    /// Send using a reusable buffer - does NOT consume the buffer.
    /// Buffer data is preserved after send, ready for next `encode()` or re-send.
    /// A failed send drops the packet and returns the error. Over TCP, a failed or cancelled
    /// write also closes the connection for sending, so later sends on every stream fail.
    pub async fn send_buffer_ref(&mut self, buffer: &mut SenderBuffer<T>) -> StrResult {
        stamp_packet(
            self.stream_id,
            &mut self.next_packet_index,
            &mut buffer.inner,
        )?;

        match &self.socket {
            StreamSendSocket::Udp(socket) => trace_err!(socket.send(&buffer.inner).await),
            StreamSendSocket::Tcp(socket) => trace_err!(tcp::send(socket, &buffer.inner).await),
        }
    }

    /// Send consuming the buffer
    pub async fn send_buffer(&mut self, mut buffer: SenderBuffer<T>) -> StrResult {
        self.send_buffer_ref(&mut buffer).await
    }
}

pub struct ReceivedPacket<T> {
    pub header: T,
    pub buffer: BytesMut,
    /// Packets of this stream went missing between the previous packet and this one.
    pub had_packet_loss: bool,
    /// This packet arrived after packets that were sent later than it, or is a duplicate.
    /// Streams that must be consumed in order should skip it.
    pub is_late: bool,
    /// Packets before this one arrived but were dropped unread as the reader fell behind, so
    /// `had_packet_loss` need not mean network loss. Never set for a late packet.
    pub dropped_unread: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Arrival {
    InOrder,
    AfterLoss,
    // After packets that were sent later than it, or a duplicate. It never reports a loss, because
    // readers that need order skip it: the gap it left was reported by the packet after it.
    Late,
}

// Follows the packet index of one stream to tell lost packets from late ones.
#[derive(Default)]
struct PacketOrder {
    next_index: u32,
    // A loss that no packet has reported yet. The next one that is not late does.
    unreported_loss: bool,
}

impl PacketOrder {
    #[inline(always)]
    fn observe(&mut self, packet_index: u32) -> Arrival {
        let behind = self.next_index.wrapping_sub(packet_index);
        if (1..=REORDER_WINDOW).contains(&behind) {
            // The expected index stays where it is, so the packets that follow are in order.
            return Arrival::Late;
        }

        // Any index but the expected one: packets in between are missing (or the count restarted).
        let after_loss = behind != 0 || self.unreported_loss;
        self.next_index = packet_index.wrapping_add(1);
        self.unreported_loss = false;
        if after_loss {
            Arrival::AfterLoss
        } else {
            Arrival::InOrder
        }
    }
}

pub struct StreamReceiver<T> {
    stream_id: StreamId,
    receiver: mpsc::UnboundedReceiver<BytesMut>,
    queue_state: Arc<QueueState>,
    order: PacketOrder,
    // Waiting packets were dropped and no packet has reported it yet.
    dropped_unread: bool,
    undecodable_packets: Occurrences,
    _phantom: PhantomData<T>,
}

impl<T> StreamReceiver<T> {
    fn new(stream_id: StreamId) -> (PacketQueue, Self) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let state = Arc::new(QueueState::default());
        let receiver = Self {
            stream_id,
            receiver,
            queue_state: Arc::clone(&state),
            order: PacketOrder::default(),
            dropped_unread: false,
            undecodable_packets: Occurrences::default(),
            _phantom: PhantomData,
        };
        (PacketQueue { sender, state }, receiver)
    }

    /// Number of received packets waiting to be read.
    #[inline(always)]
    pub fn backlog(&self) -> usize {
        self.queue_state.queued.load(Ordering::Relaxed)
    }

    /// Drop every packet that is waiting to be read, for a reader that has fallen too far behind
    /// to make use of them. The next packet read is marked as coming after a loss.
    pub fn discard_backlog(&mut self) -> usize {
        // Only what is waiting now: packets that arrive meanwhile are fresh.
        let mut discarded = 0;
        for _ in 0..self.queue_state.queued.load(Ordering::Relaxed) {
            let Ok(mut packet) = self.receiver.try_recv() else {
                break;
            };
            discarded += 1;
            // Counted one by one, so that packets arriving meanwhile find room in the queue.
            self.queue_state.queued.fetch_sub(1, Ordering::Relaxed);
            // Note its index, so that the packet is known as late if it arrives again.
            self.order.observe(packet.get_u32());
        }
        // Cleared only after emptying, else the receive loop re-sets it on the full queue and
        // fresh packets are discarded too. An overflow is missed only if the queue refills by here.
        self.queue_state.overflowed.store(false, Ordering::Relaxed);
        self.order.unreported_loss = true;
        self.dropped_unread = true;
        discarded
    }
}

impl<T: DeserializeOwned> StreamReceiver<T> {
    /// Wait for the next packet of the stream. Packets that cannot be decoded are skipped and
    /// count as lost: the only error is the end of the stream.
    pub async fn recv(&mut self) -> StrResult<ReceivedPacket<T>> {
        loop {
            let mut bytes = trace_none!(self.receiver.recv().await)?;
            self.queue_state.queued.fetch_sub(1, Ordering::Relaxed);

            if self.queue_state.overflowed.load(Ordering::Relaxed) {
                self.discard_backlog();
                continue;
            }

            // `dispatch` only lets packets through that have an index.
            let arrival = self.order.observe(bytes.get_u32());
            // After a drop the reader continues with the first new packet.
            if self.dropped_unread && arrival == Arrival::Late {
                continue;
            }

            match bincode::serde::decode_from_slice(&bytes, BINCODE_CONFIG) {
                Ok((header, bytes_read)) => {
                    // Advance past the header bytes
                    bytes.advance(bytes_read);

                    // At this point, "bytes" does not include the header anymore
                    return Ok(ReceivedPacket {
                        header,
                        buffer: bytes,
                        had_packet_loss: arrival == Arrival::AfterLoss,
                        is_late: arrival == Arrival::Late,
                        dropped_unread: std::mem::take(&mut self.dropped_unread),
                    });
                }
                // Whatever loss this packet revealed is reported with the next good one.
                Err(e) => self.undecodable(&e),
            }
        }
    }

    // An unusable packet is a lost packet.
    #[cold]
    fn undecodable(&mut self, reason: &bincode::error::DecodeError) {
        self.order.unreported_loss = true;
        if let Some(count) = self.undecodable_packets.next() {
            warn!(
                "Stream {}: dropped a packet that could not be decoded: {reason} ({count} so far)",
                self.stream_id
            );
        }
    }
}

pub enum StreamSocketBuilder {
    Tcp(net::TcpListener),
    Udp {
        socket: net::UdpSocket,
        length_prefixed: bool,
    },
}

impl StreamSocketBuilder {
    pub async fn listen_for_server(
        port: u16,
        stream_socket_config: SocketProtocol,
        send_buffer_bytes: SocketBufferSize,
        recv_buffer_bytes: SocketBufferSize,
    ) -> StrResult<Self> {
        Ok(match stream_socket_config {
            SocketProtocol::Tcp => StreamSocketBuilder::Tcp(
                tcp::bind(port, send_buffer_bytes, recv_buffer_bytes).await?,
            ),
            SocketProtocol::Udp | SocketProtocol::ThrottledUdp { .. } => StreamSocketBuilder::Udp {
                socket: udp::bind(port, send_buffer_bytes, recv_buffer_bytes).await?,
                length_prefixed: matches!(stream_socket_config, SocketProtocol::Udp),
            },
        })
    }

    pub async fn accept_from_server(self, server_ip: IpAddr, port: u16) -> StrResult<StreamSocket> {
        Ok(match self {
            StreamSocketBuilder::Udp {
                socket,
                length_prefixed,
            } => StreamSocket::udp(
                udp::connect(socket, server_ip, port, length_prefixed, None).await?,
            ),
            StreamSocketBuilder::Tcp(listener) => {
                StreamSocket::tcp(tcp::accept_from_server(listener, server_ip).await?)
            }
        })
    }

    pub async fn connect_to_client(
        client_ip: IpAddr,
        client_port: u16,
        server_port: u16,
        protocol: SocketProtocol,
        video_byterate: u32,
        send_buffer_bytes: SocketBufferSize,
        recv_buffer_bytes: SocketBufferSize,
    ) -> StrResult<StreamSocket> {
        Ok(match protocol {
            SocketProtocol::Tcp => StreamSocket::tcp(
                tcp::connect_to_client(
                    client_ip,
                    client_port,
                    send_buffer_bytes,
                    recv_buffer_bytes,
                )
                .await?,
            ),
            SocketProtocol::Udp | SocketProtocol::ThrottledUdp { .. } => {
                let socket = udp::bind(server_port, send_buffer_bytes, recv_buffer_bytes).await?;
                let (length_prefixed, throttle) = match protocol {
                    SocketProtocol::ThrottledUdp { bitrate_multiplier } => (
                        false,
                        Some(Throttle::new(video_byterate, bitrate_multiplier)),
                    ),
                    _ => (true, None),
                };
                StreamSocket::udp(
                    udp::connect(socket, client_ip, client_port, length_prefixed, throttle).await?,
                )
            }
        })
    }
}

pub struct StreamSocket {
    send_socket: StreamSendSocket,
    receive_socket: Mutex<Option<StreamReceiveSocket>>, // taken by the receive loop
    packet_queues: PacketQueues,
}

impl StreamSocket {
    fn new(send_socket: StreamSendSocket, receive_socket: StreamReceiveSocket) -> Self {
        Self {
            send_socket,
            receive_socket: Mutex::new(Some(receive_socket)),
            packet_queues: Mutex::default(),
        }
    }

    fn udp((sender, receiver): (UdpStreamSendSocket, UdpStreamReceiveSocket)) -> Self {
        Self::new(
            StreamSendSocket::Udp(Arc::new(sender)),
            StreamReceiveSocket::Udp(receiver),
        )
    }

    fn tcp((sender, receiver): (TcpStreamSendSocket, TcpStreamReceiveSocket)) -> Self {
        Self::new(
            StreamSendSocket::Tcp(sender),
            StreamReceiveSocket::Tcp(receiver),
        )
    }

    pub async fn request_stream<T>(&self, stream_id: StreamId) -> StrResult<StreamSender<T>> {
        Ok(StreamSender {
            stream_id,
            socket: self.send_socket.clone(),
            next_packet_index: 0,
            _phantom: PhantomData,
        })
    }

    pub async fn subscribe_to_stream<T>(
        &self,
        stream_id: StreamId,
    ) -> StrResult<StreamReceiver<T>> {
        let (queue, receiver) = StreamReceiver::new(stream_id);
        self.packet_queues.lock().unwrap().insert(stream_id, queue);
        Ok(receiver)
    }

    pub async fn receive_loop(&self) -> StrResult {
        let receive_socket = self.receive_socket.lock().unwrap().take();
        match receive_socket.expect("the receive loop runs once") {
            StreamReceiveSocket::Udp(socket) => {
                udp::receive_loop(socket, &self.packet_queues).await
            }
            StreamReceiveSocket::Tcp(socket) => {
                tcp::receive_loop(socket, &self.packet_queues).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use Arrival::{AfterLoss, InOrder, Late};

    fn observe_all(order: &mut PacketOrder, indices: &[u32]) -> Vec<Arrival> {
        indices.iter().map(|&index| order.observe(index)).collect()
    }

    fn expecting(next_index: u32) -> PacketOrder {
        PacketOrder {
            next_index,
            unreported_loss: false,
        }
    }

    #[test]
    fn in_order_packets_report_no_loss() {
        let mut order = PacketOrder::default();
        assert_eq!(observe_all(&mut order, &[0, 1, 2, 3]), [InOrder; 4]);
    }

    #[test]
    fn a_gap_is_reported_once() {
        let mut order = PacketOrder::default();
        assert_eq!(
            observe_all(&mut order, &[0, 1, 5, 6, 7]),
            [InOrder, InOrder, AfterLoss, InOrder, InOrder]
        );
    }

    #[test]
    fn late_and_duplicated_packets_are_not_loss() {
        let mut order = PacketOrder::default();
        // 2 arrives after 3; 3 arrives twice; neither moves the expected index back
        assert_eq!(
            observe_all(&mut order, &[0, 1, 3, 2, 3, 4, 2]),
            [InOrder, InOrder, AfterLoss, Late, Late, InOrder, Late]
        );
    }

    #[test]
    fn the_index_wraps_around() {
        assert_eq!(
            observe_all(
                &mut expecting(u32::MAX - 1),
                &[u32::MAX - 1, u32::MAX, 0, 1]
            ),
            [InOrder; 4]
        );
        // a gap across the wrap, then the missing packets arriving late
        assert_eq!(
            observe_all(&mut expecting(u32::MAX), &[1, u32::MAX, 0, 2]),
            [AfterLoss, Late, Late, InOrder]
        );
    }

    #[test]
    fn a_restarted_count_resynchronises() {
        assert_eq!(
            observe_all(&mut expecting(1_000_000), &[0, 1, 2]),
            [AfterLoss, InOrder, InOrder]
        );
    }

    #[test]
    fn an_unusable_packet_is_reported_with_the_next_one() {
        let mut order = PacketOrder::default();
        assert_eq!(observe_all(&mut order, &[0, 1]), [InOrder; 2]);
        order.unreported_loss = true; // packet 1 could not be decoded
        assert_eq!(observe_all(&mut order, &[2, 3]), [AfterLoss, InOrder]);
    }

    #[test]
    fn a_late_packet_does_not_take_a_pending_loss() {
        let mut order = PacketOrder::default();
        // 1 is missing
        assert_eq!(
            observe_all(&mut order, &[0, 2, 3]),
            [InOrder, AfterLoss, InOrder]
        );
        order.unreported_loss = true; // 3 could not be decoded
        assert_eq!(
            observe_all(&mut order, &[1, 4, 5]),
            [Late, AfterLoss, InOrder]
        );
    }

    #[test]
    fn sender_index_wraps_instead_of_overflowing() {
        let mut packet = BytesMut::new();
        packet.put_u32(0);
        packet.put_u16(VIDEO_TEST_STREAM);
        packet.put_u32(0);
        packet.put_slice(&[1, 2, 3]);

        let mut index = u32::MAX;
        stamp_packet(VIDEO_TEST_STREAM, &mut index, &mut packet).unwrap();
        assert_eq!(index, 0);
        assert_eq!(
            &packet[..],
            &[0, 0, 0, 9, 0, 3, 255, 255, 255, 255, 1, 2, 3]
        );

        let mut never_encoded = BytesMut::new();
        assert!(stamp_packet(VIDEO_TEST_STREAM, &mut index, &mut never_encoded).is_err());
    }

    // A reader that drops a full queue itself has handled the overflow: what arrives next is new.
    #[tokio::test]
    async fn a_full_queue_is_dropped_once() {
        let (queue, mut receiver) = StreamReceiver::<()>::new(0);
        let queues = Mutex::new(HashMap::from([(0, queue)]));
        let log = ReceiveLog::default();
        let arrive = |packet_index: u32| {
            let mut packet = BytesMut::new();
            packet.put_u16(0); // stream id
            packet.put_u32(packet_index);
            dispatch(&queues, packet, &log).unwrap();
        };

        // One more than fits.
        let first_new = MAX_QUEUED_PACKETS as u32 + 1;
        for packet_index in 0..first_new {
            arrive(packet_index);
        }
        assert_eq!(receiver.discard_backlog(), MAX_QUEUED_PACKETS);

        for packet_index in first_new..first_new + 3 {
            arrive(packet_index);
        }
        assert_eq!(receiver.backlog(), 3);
        drop(queues); // a missing packet is then an error, and not waited for
        for dropped_unread in [true, false, false] {
            let packet = receiver.recv().await.unwrap();
            assert_eq!(packet.dropped_unread, dropped_unread);
        }
    }

    const VIDEO_TEST_STREAM: StreamId = 3;
}
