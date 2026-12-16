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
    mem,
    net::IpAddr,
    ops::{Deref, DerefMut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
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

// Packets a stream holds for a slow reader (0.6 s of video at 150 Mbps, 0.17 s at 500); more are
// dropped, seen as packet loss. Not larger: a new keyframe comes sooner than a reader catches up.
pub const MAX_QUEUED_PACKETS: usize = 8192;

// A packet that arrives this many places (or fewer) after its turn is taken as late or
// duplicated. Farther back than that, the sender must have started counting again.
const REORDER_WINDOW: u32 = 4096;

// A wrong index can move the expected one past the stream. If only packets that it skipped keep
// coming for this long, newer and newer ones, they are the stream.
const MAX_LATE_TIME: Duration = Duration::from_secs(1);
const MAX_LATE_PAUSE: Duration = Duration::from_millis(100);
const MIN_NEWER_PACKETS: u32 = 32;
// This many packets in their turn after a jump prove it real. Half as many as above, so that copies
// of them cannot pass for a stream.
const MIN_FOLLOWERS: u32 = MIN_NEWER_PACKETS / 2;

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

#[derive(Default)]
struct Incoming {
    queues: HashMap<StreamId, PacketQueue>,
    // Packets from the peer. A count, as reading the clock for each would cost time.
    received: u64,
}

type PacketQueues = Mutex<Incoming>;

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
    let mut incoming = packet_queues.lock().unwrap();
    incoming.received += 1;
    if let Some(queue) = incoming.queues.get(&stream_id) {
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
        // Keeps the unused capacity for a larger payload.
        self.header_bytes.unsplit(mem::take(&mut self.buffer_bytes))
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
    late_run: Option<LateRun>,
    last_jump: Jump,
}

#[derive(Default)]
struct Jump {
    // Start of the first jump that was not proven real before the next one. The stream can be
    // hidden from here on.
    from: u32,
    to: u32,
    followers: u32, // since `from`, without those since `to`
}

struct LateRun {
    start: Instant,
    newest_index: u32,
    newest_at: Instant,
    advances: u32, // how many were newer than all before
}

impl PacketOrder {
    /// `now` is only called for late packets.
    #[inline(always)]
    fn observe(&mut self, packet_index: u32, now: impl FnOnce() -> Instant) -> Arrival {
        let behind = self.next_index.wrapping_sub(packet_index);
        if behind != 0 {
            // The packet before is only a duplicate: it does not tell where the stream is.
            if behind == 1
                || (2..=REORDER_WINDOW).contains(&behind)
                    && !self.is_hidden_stream(packet_index, now())
            {
                // The expected index stays where it is, so the packets that follow are in order.
                return Arrival::Late;
            }
            self.note_jump(packet_index);
        }
        self.late_run = None;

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

    fn followers(&self) -> u32 {
        self.next_index
            .wrapping_sub(self.last_jump.to)
            .wrapping_sub(1)
    }

    #[cold]
    fn note_jump(&mut self, packet_index: u32) {
        let followers = self.followers();
        let jump = &mut self.last_jump;
        if (packet_index.wrapping_sub(self.next_index) as i32) > 0 {
            jump.followers += followers.min(MIN_FOLLOWERS);
            if jump.followers >= MIN_FOLLOWERS {
                jump.from = self.next_index;
                jump.followers = 0;
            }
        } else {
            // The count restarted, and this may not be where.
            jump.from = packet_index.wrapping_sub(REORDER_WINDOW);
            jump.followers = 0;
        }
        jump.to = packet_index;
    }

    // Call for each late packet. Returns true if they are not late but the stream.
    #[cold]
    fn is_hidden_stream(&mut self, packet_index: u32, now: Instant) -> bool {
        let jump = &self.last_jump;
        // The jump was real, or this is from before it: read already, or lost.
        if self.followers() >= MIN_FOLLOWERS || (packet_index.wrapping_sub(jump.from) as i32) < 0 {
            return false;
        }
        let run = match &mut self.late_run {
            // Repeats do not count, or they would keep a run going.
            Some(run) if now.duration_since(run.newest_at) <= MAX_LATE_PAUSE => run,
            run => {
                *run = Some(LateRun {
                    start: now,
                    newest_index: packet_index,
                    newest_at: now,
                    advances: 0,
                });
                return false;
            }
        };
        if (packet_index.wrapping_sub(run.newest_index) as i32) <= 0 {
            return false;
        }
        run.newest_index = packet_index;
        run.newest_at = now;
        run.advances += 1;
        run.advances >= MIN_NEWER_PACKETS && now - run.start >= MAX_LATE_TIME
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
        // Only what is waiting now: packets that arrive meanwhile are fresh, and find room at once.
        let waiting = self.queue_state.queued.swap(0, Ordering::Relaxed);
        let mut discarded = 0;
        while discarded < waiting
            && let Ok(mut packet) = self.receiver.try_recv()
        {
            discarded += 1;
            // Note its index, so that the packet is known as late if it arrives again.
            self.order.observe(packet.get_u32(), Instant::now);
        }
        // The last one can be counted already but not sent yet.
        self.queue_state
            .queued
            .fetch_add(waiting - discarded, Ordering::Relaxed);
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
            let arrival = self.order.observe(bytes.get_u32(), Instant::now);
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
                        dropped_unread: mem::take(&mut self.dropped_unread),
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
        let mut incoming = self.packet_queues.lock().unwrap();
        incoming.queues.insert(stream_id, queue);
        Ok(receiver)
    }

    pub fn received_packets(&self) -> u64 {
        self.packet_queues.lock().unwrap().received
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
    use std::ops::Range;

    fn observe_all(order: &mut PacketOrder, indices: &[u32]) -> Vec<Arrival> {
        let now = Instant::now();
        let observe = |&index| order.observe(index, || now);
        indices.iter().map(observe).collect()
    }

    fn expecting(next_index: u32) -> PacketOrder {
        PacketOrder {
            next_index,
            ..Default::default()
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
    fn late_packets_do_not_move_the_expected_index() {
        for jumps in [&[130][..], &[130, 300], &[4000]] {
            let mut order = PacketOrder::default();
            assert_eq!(order.observe(0, Instant::now), InOrder);
            for &jump in jumps {
                assert_eq!(order.observe(jump, Instant::now), AfterLoss);
            }
            let last = *jumps.last().unwrap();
            let now = Instant::now();
            for late in (0..=last).chain((0..=last).rev()) {
                assert_eq!(order.observe(late, || now), Late, "{late}");
            }
            assert_eq!(order.observe(last + 1, Instant::now), InOrder);
        }
    }

    // Observes the packets at the given ms. Returns how many were late before one was not.
    fn late_at_first(order: &mut PacketOrder, packets: impl Iterator<Item = (u64, u32)>) -> usize {
        let start = Instant::now();
        let is_late = |(ms, index): &(u64, u32)| {
            order.observe(*index, || start + Duration::from_millis(*ms)) == Late
        };
        packets.take_while(is_late).count()
    }

    // One wrong index must not hide the stream until it has caught up, also when packets are lost,
    // swapped or repeated.
    #[test]
    fn a_forged_index_hides_the_stream_for_a_second() {
        for (forged, hidden) in [
            (&[1000][..], 102),
            (&[4000], 102),
            (&[4000, 4001, 4000, 3000], 113),
            (&[1000, 4000], 102),
            (&[1000, 1001, 4000], 102),
            (&[1000, 4000, 2000, 100_000], 102),
            (&[100_000, 3000], 102),
        ] {
            for (lost, restarted) in [(1, false), (3, false), (100, false), (100, true)] {
                let mut order = expecting(if restarted { 10_000 } else { 100 });
                if restarted {
                    // Two jumps, the first one nearly proven, and then the count starts again.
                    observe_all(&mut order, &(10_010..10_026).collect::<Vec<_>>());
                    observe_all(&mut order, &[10_100, 99]);
                }
                observe_all(&mut order, forged);
                let last = order.next_index - 1;
                let packets = (0..).filter(|n| n % lost != 1).flat_map(|n| {
                    let index = 100 + (n ^ 1) as u32;
                    [last, index, index - 30].map(|index| (10 * n, index))
                });
                assert!(
                    late_at_first(&mut order, packets) <= 3 * hidden,
                    "{forged:?}"
                );
                assert!(order.next_index <= 102 + hidden as u32, "{forged:?}");
            }
        }
    }

    #[test]
    fn a_paced_replay_is_late() {
        for lost in [0, 1, 50] {
            let mut order = PacketOrder::default();
            let start = Instant::now();
            let received = (0..200).filter(|index| !(150 - lost..150).contains(index));
            received.for_each(|index| assert_ne!(order.observe(index, || start), Late));
            for index in 0..200 {
                let now = || start + Duration::from_millis(10 * u64::from(index));
                assert_eq!(order.observe(index, now), Late, "{index}");
            }
            assert_eq!(order.observe(200, Instant::now), InOrder);
        }
    }

    #[test]
    fn a_jump_is_confirmed_in_spite_of_losses() {
        let mut order = PacketOrder::default();
        let start = Instant::now();
        for index in (0..1000).filter(|index| index % 10 != 0) {
            assert_ne!(order.observe(index, || start), Late);
        }
        for index in 0..900 {
            let now = || start + Duration::from_millis(10 * u64::from(index));
            assert_eq!(order.observe(index, now), Late, "{index}");
        }
    }

    #[test]
    fn repeated_packets_are_late_for_however_long() {
        fn expect_late(packets: impl Iterator<Item = (u64, u32)>) {
            let mut order = PacketOrder::default();
            assert_eq!(order.observe(999, Instant::now), AfterLoss);
            let start = Instant::now();
            for (ms, index) in packets {
                let now = || start + Duration::from_millis(ms);
                assert_eq!(order.observe(index, now), Late, "{index} at {ms} ms");
            }
            assert_eq!(order.observe(1000, Instant::now), InOrder);
        }
        let steady = |index: fn(u64) -> u32| (0..500).map(move |n| (10 * n, index(n)));
        // the same one, with a pause and without
        expect_late([(0, 0), (1050, 0), (3000, 0), (3000, 1)].into_iter());
        expect_late(steady(|_| 5));
        // 40 packets, the last of them for more than a second, then the next one
        expect_late(steady(|n| n.min(if n < 200 { 39 } else { 40 }) as u32));
        // some over and over, or that go back
        expect_late(steady(|n| (n % 2) as u32));
        expect_late(steady(|n| (n % 33) as u32));
        expect_late(steady(|n| (n % 90) as u32));
        expect_late(steady(|n| 600 - n as u32));
        // for long enough, but too few
        expect_late((0..32).map(|n| (40 * n, n as u32)));
        // two bursts with a pause in between, and too short a run
        let burst = |ms| (0..500).map(move |n| (ms, n));
        expect_late(burst(0).chain(burst(1050)));
        expect_late((0..99).map(|n| (10 * n, n as u32)));
    }

    #[test]
    fn single_late_packets_do_not_add_up() {
        let mut order = expecting(1000);
        let start = Instant::now();
        // Every other packet is lost at first, so no jump is ever proven.
        for n in 0..500 {
            let now = || start + Duration::from_millis(10 * u64::from(n));
            assert_eq!(order.observe(1001 + 2 * n, now), AfterLoss);
            assert_eq!(order.observe(1000 + n, now), Late, "{n}");
        }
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
    fn a_small_payload_does_not_shrink_the_buffer() {
        let mut buffer = SenderBuffer::<()>::new(VIDEO_TEST_STREAM, 0).unwrap();
        buffer.encode(&()).unwrap().resize(1000, 0);
        // Once more, as growing leaves the exact size.
        buffer.encode(&()).unwrap().resize(1000, 0);
        let capacity = buffer.capacity();
        buffer.encode(&()).unwrap().resize(10, 0);
        assert_eq!(buffer.capacity(), capacity);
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

    fn subscribed() -> (PacketQueues, StreamReceiver<()>) {
        let (queue, receiver) = StreamReceiver::new(0);
        let queues = PacketQueues::default();
        queues.lock().unwrap().queues.insert(0, queue);
        (queues, receiver)
    }

    fn arrive(queues: &PacketQueues, packet_indices: Range<u32>) {
        let packet = |packet_index| {
            let mut packet = BytesMut::new();
            packet.put_u16(0); // stream id
            packet.put_u32(packet_index);
            packet
        };
        // Made beforehand, to arrive as fast as possible.
        let packets: Vec<_> = packet_indices.map(packet).collect();
        let log = ReceiveLog::default();
        for packet in packets {
            dispatch(queues, packet, &log).unwrap();
        }
    }

    // A reader that drops a full queue itself has handled the overflow: what arrives next is new.
    #[tokio::test]
    async fn a_full_queue_is_dropped_once() {
        let (queues, mut receiver) = subscribed();

        // One more than fits.
        let first_new = MAX_QUEUED_PACKETS as u32 + 1;
        arrive(&queues, 0..first_new);
        assert_eq!(receiver.discard_backlog(), MAX_QUEUED_PACKETS);

        arrive(&queues, first_new..first_new + 3);
        assert_eq!(receiver.backlog(), 3);
        drop(queues); // a missing packet is then an error, and not waited for
        for dropped_unread in [true, false, false] {
            let packet = receiver.recv().await.unwrap();
            assert_eq!(packet.dropped_unread, dropped_unread);
        }
    }

    // Once one packet that arrives during a drop is kept, all after it must be: a gap would look
    // like a network loss.
    #[test]
    fn a_drop_makes_room_at_once() {
        const FULL: u32 = MAX_QUEUED_PACKETS as u32;
        for _ in 0..50 {
            let (queues, mut receiver) = subscribed();
            arrive(&queues, 0..FULL);
            std::thread::scope(|scope| {
                scope.spawn(|| arrive(&queues, FULL..2 * FULL));
                while !receiver.queue_state.overflowed.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
                assert_eq!(receiver.discard_backlog(), MAX_QUEUED_PACKETS);
            });
            let left = 2 * FULL - receiver.backlog() as u32..2 * FULL;
            for packet_index in left {
                let packet = receiver.receiver.try_recv().unwrap();
                assert_eq!(packet[..], packet_index.to_be_bytes());
            }
        }
    }

    // Not packet by packet, or some that arrive during the drop are kept and later ones are not.
    #[test]
    fn a_drop_makes_all_its_room_in_one_step() {
        let (queues, mut receiver) = subscribed();
        let state = Arc::clone(&receiver.queue_state);
        let watching = std::sync::Barrier::new(2);
        for _ in 0..50 {
            arrive(&queues, 0..MAX_QUEUED_PACKETS as u32);
            std::thread::scope(|scope| {
                let first_change = scope.spawn(|| {
                    watching.wait();
                    std::iter::repeat_with(|| state.queued.load(Ordering::Relaxed))
                        .find(|&queued| queued != MAX_QUEUED_PACKETS)
                });
                watching.wait();
                assert_eq!(receiver.discard_backlog(), MAX_QUEUED_PACKETS);
                assert_eq!(first_change.join().unwrap(), Some(0));
            });
        }
    }

    #[tokio::test]
    async fn a_drop_still_counts_a_packet_that_is_about_to_be_sent() {
        let (queues, mut receiver) = subscribed();
        arrive(&queues, 0..2);
        // `dispatch` counts a packet before it sends it.
        receiver.queue_state.queued.fetch_add(1, Ordering::Relaxed);
        assert_eq!(receiver.discard_backlog(), 2);
        assert_eq!(receiver.backlog(), 1);
        let packet = BytesMut::from(&2_u32.to_be_bytes()[..]);
        queues.lock().unwrap().queues[&0]
            .sender
            .send(packet)
            .unwrap();
        receiver.recv().await.unwrap();
        assert_eq!(receiver.backlog(), 0);
    }

    #[test]
    fn a_drop_does_not_hide_the_stream_for_longer() {
        let (_queues, mut receiver) = subscribed();
        receiver.order = expecting(100);
        assert_eq!(receiver.order.observe(4000, Instant::now), AfterLoss);
        let packets = |range: Range<u32>| range.map(|n| (10 * u64::from(n), 100 + n));
        let start = Instant::now();
        for (ms, index) in packets(0..90) {
            let now = || start + Duration::from_millis(ms);
            assert_eq!(receiver.order.observe(index, now), Late);
        }
        receiver.discard_backlog();
        for (ms, index) in packets(90..100) {
            let now = || start + Duration::from_millis(ms);
            assert_eq!(receiver.order.observe(index, now), Late);
        }
        let now = || start + Duration::from_secs(1);
        assert_eq!(receiver.order.observe(200, now), AfterLoss);
    }

    #[tokio::test]
    async fn only_an_overflow_drops_the_queue() {
        const FULL: u32 = MAX_QUEUED_PACKETS as u32;
        for (arrived, expected) in [(FULL - 1, FULL - 1), (FULL, FULL), (FULL + 1, 0)] {
            let (queues, mut receiver) = subscribed();
            arrive(&queues, 0..arrived);
            drop(queues); // the stream ends after the last packet
            let mut read = 0;
            while receiver.recv().await.is_ok() {
                read += 1;
            }
            assert_eq!(read, expected, "{arrived} arrived");
        }
    }

    const VIDEO_TEST_STREAM: StreamId = 3;
}
