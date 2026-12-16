// Each test is a way a stream socket used to stop working (or crash the process) because of what
// the peer or a third device sent or failed to accept, run on each protocol it applies to.
#![cfg(target_os = "linux")]

mod common;

use alvr_session::{SocketBufferSize, SocketProtocol};
use alvr_sockets::{
    AUDIO, MAX_QUEUED_PACKETS, ReceivedPacket, SenderBuffer, StreamReceiver, StreamSocket,
    StreamSocketBuilder, VIDEO, VideoFrameHeaderPacket,
};
use common::*;
use std::{
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    sync::Arc,
    time::Duration,
};
use tokio::task::JoinHandle;

type VideoReceiver = StreamReceiver<VideoFrameHeaderPacket>;

struct Receiving {
    socket: Arc<StreamSocket>,
    peer: RawPeer,
    local: SocketAddr,
    receiver: VideoReceiver,
    receive_task: JoinHandle<Result<(), String>>,
}

// A socket under test that receives video from a raw peer.
async fn receiving_socket(protocol: &SocketProtocol) -> Receiving {
    let (peer, peer_port) = RawPeer::bind(protocol);
    let local_port = free_port();
    let socket = server_socket_against(protocol.clone(), peer_port, local_port).await;
    let peer = peer.accept();

    let receiver = socket.subscribe_to_stream(VIDEO).await.unwrap();
    let socket = Arc::new(socket);
    let receive_task = spawn_receive_loop(&socket);

    Receiving {
        socket,
        peer,
        local: (LOCALHOST, local_port).into(),
        receiver,
        receive_task,
    }
}

async fn expect_packet(
    receiver: &mut VideoReceiver,
    what: &str,
) -> ReceivedPacket<VideoFrameHeaderPacket> {
    let packet = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("{what}: no packet delivered"))
        .unwrap_or_else(|e| panic!("{what}: receiver failed: {e}"));
    assert_eq!(&packet.buffer[..], &KNOWN_PAYLOAD, "{what}");
    packet
}

async fn wait_for_backlog(receiver: &VideoReceiver, packets: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while receiver.backlog() < packets {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only {} of {packets} packets waiting", receiver.backlog()));
}

#[tokio::test]
async fn malformed_packets_are_dropped() {
    for (name, protocol) in protocols() {
        let mut socket = receiving_socket(&protocol).await;

        let mut junk: Vec<Vec<u8>> = vec![
            framed(&protocol, &[0x00]),             // half a stream id
            framed(&protocol, &[0x00, 0x03, 0, 0]), // half a packet index
            // a header cut short
            framed(&protocol, &golden_packet(0)[..9]),
        ];
        if !is_tcp(&protocol) {
            junk.push(vec![]); // empty datagram
            junk.push(vec![0x07]); // one byte
            junk.push(vec![0, 0, 0, 100]); // a length and nothing else
            junk.push(vec![0, 0, 0, 0]);
            junk.push(vec![0, 0, 0, 100, 0x00, 0x03, 0, 0, 0, 0]); // length longer than data
        }
        for bytes in &junk {
            socket.peer.send(bytes, socket.local);
        }

        socket
            .peer
            .send(&golden_wire_bytes(&protocol, 1), socket.local);
        expect_packet(&mut socket.receiver, name).await;

        socket
            .peer
            .send(&golden_wire_bytes(&protocol, 2), socket.local);
        let packet = expect_packet(&mut socket.receiver, name).await;
        assert!(!packet.had_packet_loss, "{name}");
        assert!(
            !socket.receive_task.is_finished(),
            "{name}: receive loop ended"
        );
    }
}

#[tokio::test]
async fn stray_udp_sender_cannot_break_the_stream() {
    for (name, protocol) in protocols() {
        if is_tcp(&protocol) {
            continue;
        }
        let mut socket = receiving_socket(&protocol).await;
        let stranger = UdpSocket::bind((LOCALHOST, 0)).unwrap();

        for bytes in [
            &[0u8, 0, 0, 100][..],
            &[0, 0, 0, 0],
            &[0xff; 3],
            &[],
            &golden_wire_bytes(&protocol, 7)[..],
        ] {
            stranger.send_to(bytes, socket.local).unwrap();
        }

        socket
            .peer
            .send(&golden_wire_bytes(&protocol, 0), socket.local);
        let packet = expect_packet(&mut socket.receiver, name).await;
        assert!(!packet.had_packet_loss, "{name}: stranger's packet counted");
        assert_eq!(socket.socket.received_packets(), 1, "{name}");
        assert!(
            !socket.receive_task.is_finished(),
            "{name}: receive loop ended"
        );
    }
}

#[tokio::test]
async fn oversize_send_does_not_block_later_sends() {
    for (name, protocol) in protocols() {
        let (peer, peer_port) = RawPeer::bind(&protocol);
        let socket = StreamSocketBuilder::connect_to_client(
            LOCALHOST,
            peer_port,
            free_port(),
            protocol.clone(),
            0, // lowest throttle rate: waiting for the oversize packet's turn takes over a second
            SocketBufferSize::Default,
            SocketBufferSize::Default,
        )
        .await
        .unwrap();
        let mut peer = peer.accept();
        let mut sender = socket
            .request_stream::<VideoFrameHeaderPacket>(VIDEO)
            .await
            .unwrap();

        // Larger than any UDP datagram can be, or than the other end accepts over TCP (8 MiB).
        let size = 9 << 20;
        let mut big = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, size).unwrap();
        big.encode(&known_header()).unwrap().resize(size, 0);
        let refused =
            tokio::time::timeout(Duration::from_millis(200), sender.send_buffer_ref(&mut big))
                .await
                .unwrap_or_else(|_| panic!("{name}: the oversize packet waited for its turn"));
        assert!(refused.is_err(), "{name}");

        let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, PAYLOAD_SIZE).unwrap();
        for _ in 0..3 {
            buffer
                .encode(&known_header())
                .unwrap()
                .extend_from_slice(&KNOWN_PAYLOAD);
            sender
                .send_buffer_ref(&mut buffer)
                .await
                .unwrap_or_else(|e| panic!("{name}: send after an oversize packet failed: {e}"));
        }
        // The oversize packet used index 0.
        let expected = golden_wire_bytes(&protocol, 1);
        assert_eq!(peer.receive(expected.len()), expected, "{name}");
    }
}

// The largest TCP packet that is sent is also the largest that is accepted.
#[tokio::test]
async fn tcp_packets_up_to_the_size_limit_get_through() {
    const LIMIT: usize = 8 << 20;

    let mut pair = connected_pair(SocketProtocol::Tcp).await;
    let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, LIMIT).unwrap();
    for (size, fits) in [(LIMIT - 1, true), (LIMIT, true), (LIMIT + 1, false)] {
        buffer.encode(&known_header()).unwrap();
        let payload_size = size - buffer.len();
        buffer.get_mut().resize(payload_size, 0x5a);
        assert_eq!(buffer.len(), size);

        if fits {
            let (sent, received) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    pair.sender.send_buffer_ref(&mut buffer),
                    pair.receiver.recv()
                )
            })
            .await
            .unwrap();
            sent.unwrap();
            assert_eq!(received.unwrap().buffer.len(), payload_size);
        } else {
            assert!(pair.sender.send_buffer_ref(&mut buffer).await.is_err());
        }
    }
}

// The other end cannot follow a TCP stream after half a packet: nothing may be sent after it.
#[tokio::test]
async fn an_interrupted_tcp_send_closes_the_connection() {
    const SIZE: usize = 8_000_000; // far more than fits in the socket buffers

    let protocol = SocketProtocol::Tcp;
    let (peer, peer_port) = RawPeer::bind(&protocol);
    let socket = StreamSocketBuilder::connect_to_client(
        LOCALHOST,
        peer_port,
        free_port(),
        protocol,
        0,
        SocketBufferSize::Custom(4096),
        SocketBufferSize::Default,
    )
    .await
    .unwrap();
    let _peer = peer.accept(); // never reads

    let mut video = socket.request_stream(VIDEO).await.unwrap();
    let mut big = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, SIZE).unwrap();
    big.encode(&known_header()).unwrap().resize(SIZE, 0);
    let interrupted = video.send_buffer_ref(&mut big);
    tokio::time::timeout(Duration::from_millis(200), interrupted)
        .await
        .expect_err("the whole packet was sent");

    // All streams share the connection.
    let mut audio = socket.request_stream::<()>(AUDIO).await.unwrap();
    let mut small = SenderBuffer::<()>::new(AUDIO, 0).unwrap();
    small.encode(&()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), audio.send_buffer_ref(&mut small))
        .await
        .expect("still writing to the connection");
    assert!(result.is_err());
}

#[tokio::test]
async fn refused_packets_do_not_end_the_receive_loop() {
    for (name, protocol) in protocols() {
        if is_tcp(&protocol) {
            continue;
        }
        // Nothing listens on the peer's port yet, so what is sent there is refused (ICMP port
        // unreachable). That is what happens while the other end restarts.
        let peer_port = free_port();
        let local_port = free_port();
        let socket = server_socket_against(protocol.clone(), peer_port, local_port).await;
        let mut sender = socket
            .request_stream::<VideoFrameHeaderPacket>(VIDEO)
            .await
            .unwrap();
        let mut receiver: VideoReceiver = socket.subscribe_to_stream(VIDEO).await.unwrap();
        let socket = Arc::new(socket);
        let receive_task = spawn_receive_loop(&socket);

        // One packet only: the refusal then stays pending on the socket (the next send or receive
        // call reports it, whichever comes first).
        let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, PAYLOAD_SIZE).unwrap();
        buffer
            .encode(&known_header())
            .unwrap()
            .extend_from_slice(&KNOWN_PAYLOAD);
        sender.send_buffer_ref(&mut buffer).await.ok();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The peer comes up: both directions must work.
        let peer = UdpSocket::bind((LOCALHOST, peer_port)).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.send_to(&golden_wire_bytes(&protocol, 0), (LOCALHOST, local_port))
            .unwrap();
        expect_packet(&mut receiver, name).await;
        assert!(
            !receive_task.is_finished(),
            "{name}: receive loop ended after a refused packet"
        );

        buffer
            .encode(&known_header())
            .unwrap()
            .extend_from_slice(&KNOWN_PAYLOAD);
        sender
            .send_buffer_ref(&mut buffer)
            .await
            .unwrap_or_else(|e| panic!("{name}: send after the peer came up failed: {e}"));
        let mut received = [0; 2048];
        let size = peer
            .recv(&mut received)
            .unwrap_or_else(|e| panic!("{name}: nothing arrived at the peer: {e}"));
        assert_eq!(&received[size - 8..size], &KNOWN_PAYLOAD, "{name}");
    }
}

#[tokio::test]
async fn reordered_packets_are_not_reported_as_loss() {
    for (name, protocol) in protocols() {
        let mut socket = receiving_socket(&protocol).await;

        // (packet index, packets were lost before this one, it arrives after a later packet)
        let sequence = [
            (0, false, false),
            (1, false, false),
            (3, true, false), // 2 is missing so far
            (2, false, true), // nothing new is missing
            (4, false, false),
            (4, false, true), // duplicate
            (5, false, false),
            (9, true, false), // 6, 7, 8 lost
            (10, false, false),
        ];
        for (packet_index, expect_loss, expect_late) in sequence {
            socket
                .peer
                .send(&golden_wire_bytes(&protocol, packet_index), socket.local);
            let packet = expect_packet(&mut socket.receiver, name).await;
            assert_eq!(
                (packet.had_packet_loss, packet.is_late),
                (expect_loss, expect_late),
                "{name}: packet {packet_index}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_queue_is_bounded() {
    const SENT: u32 = 30_000;

    for (name, protocol) in protocols() {
        let mut socket = receiving_socket(&protocol).await;

        // Nobody reads the stream while the peer keeps sending.
        let local = socket.local;
        let wire_protocol = protocol.clone();
        let mut peer = socket.peer;
        let peer = tokio::task::spawn_blocking(move || {
            for packet_index in 0..SENT {
                peer.send(&golden_wire_bytes(&wire_protocol, packet_index), local);
                if packet_index % 100 == 99 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            peer
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !socket.receive_task.is_finished(),
            "{name}: receive loop ended"
        );

        let mut queued = 0;
        while let Ok(packet) =
            tokio::time::timeout(Duration::from_millis(200), socket.receiver.recv()).await
        {
            packet.unwrap();
            queued += 1;
        }
        // The queue filled up and the rest was dropped. What it still held is older than what
        // was dropped, so a reader that comes back is not made to work through it.
        println!("QUEUE {name:14} {queued} of {SENT} stale packets were handed to the reader");
        assert!(
            queued < 1024,
            "{name}: {queued} stale packets were delivered after the queue overflowed"
        );

        // Once the reader is back, new packets get through and the gap is reported.
        let mut peer = peer;
        peer.send(&golden_wire_bytes(&protocol, SENT), socket.local);
        let packet = expect_packet(&mut socket.receiver, name).await;
        assert!(
            packet.had_packet_loss,
            "{name}: dropped packets not reported"
        );
        assert!(
            packet.dropped_unread,
            "{name}: the drop looks like a network loss"
        );

        // A real loss after that is only a loss.
        peer.send(&golden_wire_bytes(&protocol, SENT + 2), socket.local);
        let packet = expect_packet(&mut socket.receiver, name).await;
        assert!(packet.had_packet_loss && !packet.dropped_unread, "{name}");
    }
}

// Packets that arrive while a full queue is being emptied are new: they must get through, and not
// be turned away and look like a network loss. TCP, because there every gap was made by the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packets_arriving_during_a_drop_are_kept() {
    const SENT: u32 = 40_000;

    let mut socket = receiving_socket(&SocketProtocol::Tcp).await;
    let (mut peer, local) = (socket.peer, socket.local);
    let sender = std::thread::spawn(move || {
        for packet_index in 0..SENT {
            peer.send(
                &golden_wire_bytes(&SocketProtocol::Tcp, packet_index),
                local,
            );
            if packet_index % 20 == 19 {
                std::thread::sleep(Duration::from_micros(100));
            }
        }
        peer
    });

    // The reader comes back when the queue has overflowed, while the peer is still sending.
    wait_for_backlog(&socket.receiver, MAX_QUEUED_PACKETS).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (mut drops, mut losses) = (0, 0);
    while let Ok(packet) =
        tokio::time::timeout(Duration::from_millis(500), socket.receiver.recv()).await
    {
        let packet = packet.unwrap();
        drops += packet.dropped_unread as u32;
        losses += (packet.had_packet_loss && !packet.dropped_unread) as u32;
    }
    println!("DROP {drops} drops, {losses} gaps that look like a network loss");
    assert!(drops >= 1);
    assert_eq!(losses, 0);

    // One more packet shows that the end of the stream was not lost either.
    let mut peer = sender.join().unwrap();
    peer.send(&golden_wire_bytes(&SocketProtocol::Tcp, SENT), local);
    let packet = expect_packet(&mut socket.receiver, "after the stream").await;
    assert!(!packet.had_packet_loss);
}

// After a drop the reader continues with the first new packet, even if older packets arrive again.
#[tokio::test]
async fn nothing_older_is_read_after_a_drop() {
    const SENT: u32 = 150;

    for (name, protocol) in protocols() {
        let mut socket = receiving_socket(&protocol).await;
        for packet_index in 0..SENT {
            let bytes = golden_wire_bytes(&protocol, packet_index);
            socket.peer.send(&bytes, socket.local);
        }
        expect_packet(&mut socket.receiver, name).await;
        let waiting = SENT as usize - 1;
        wait_for_backlog(&socket.receiver, waiting).await;
        assert_eq!(socket.receiver.discard_backlog(), waiting, "{name}");

        // 0 was read and the others were dropped: none may take the place of the first new one.
        for packet_index in 0..SENT + 2 {
            let mut packet = golden_packet(packet_index);
            packet.extend_from_slice(&packet_index.to_be_bytes());
            let bytes = framed(&protocol, &packet);
            socket.peer.send(&bytes, socket.local);
        }
        for (packet_index, first) in [(SENT, true), (SENT + 1, false)] {
            let packet = tokio::time::timeout(Duration::from_secs(2), socket.receiver.recv())
                .await
                .unwrap_or_else(|_| panic!("{name}: no packet delivered"))
                .unwrap();
            assert_eq!(
                &packet.buffer[KNOWN_PAYLOAD.len()..],
                &packet_index.to_be_bytes(),
                "{name}"
            );
            assert!(!packet.is_late, "{name}");
            assert_eq!(packet.had_packet_loss, first, "{name}");
            assert_eq!(packet.dropped_unread, first, "{name}");
        }
    }
}

#[tokio::test]
async fn tcp_accept_ignores_other_hosts() {
    let port = free_port();
    let builder = StreamSocketBuilder::listen_for_server(
        port,
        SocketProtocol::Tcp,
        SocketBufferSize::Default,
        SocketBufferSize::Default,
    )
    .await
    .unwrap();

    // The expected server is 127.0.0.2. Something else (127.0.0.1) connects first.
    let server_ip = Ipv4Addr::new(127, 0, 0, 2);
    let accept = tokio::spawn(builder.accept_from_server(server_ip.into(), port));

    let _stranger = TcpStream::connect((LOCALHOST, port)).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let server = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .unwrap();
    server
        .bind(&SocketAddr::from((server_ip, 0)).into())
        .unwrap();
    server
        .connect(&SocketAddr::from((LOCALHOST, port)).into())
        .unwrap();

    let result = tokio::time::timeout(Duration::from_secs(2), accept)
        .await
        .expect("accept did not return")
        .unwrap();
    assert!(
        result.is_ok(),
        "a connection from another host made accept fail: {}",
        result.err().unwrap()
    );
}

#[tokio::test]
async fn throttled_udp_rate_does_not_overflow() {
    for video_byterate in [0, 1_000_000, u32::MAX / 2, u32::MAX] {
        for bitrate_multiplier in [1.0, 2.0, 1000.0] {
            let (_peer, peer_port) = RawPeer::bind(&SocketProtocol::Udp);
            StreamSocketBuilder::connect_to_client(
                LOCALHOST,
                peer_port,
                free_port(),
                SocketProtocol::ThrottledUdp { bitrate_multiplier },
                video_byterate,
                SocketBufferSize::Default,
                SocketBufferSize::Default,
            )
            .await
            .unwrap();
        }
    }
}

// A packet bigger than the throttle's burst size must still go out (old servers send a whole
// video frame in one datagram when FEC is off), on every protocol.
#[tokio::test]
async fn large_datagrams_get_through() {
    const SIZE: usize = 60_000;

    for (name, protocol) in protocols() {
        let (peer, peer_port) = RawPeer::bind(&protocol);
        let socket = StreamSocketBuilder::connect_to_client(
            LOCALHOST,
            peer_port,
            free_port(),
            protocol.clone(),
            0, // lowest throttle rate: the burst size is a few kilobytes
            SocketBufferSize::Default,
            SocketBufferSize::Default,
        )
        .await
        .unwrap();
        let mut peer = peer.accept();
        let mut sender = socket
            .request_stream::<VideoFrameHeaderPacket>(VIDEO)
            .await
            .unwrap();

        let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, SIZE).unwrap();
        buffer.encode(&known_header()).unwrap().resize(SIZE, 0x5a);
        let sent = buffer.len();
        tokio::time::timeout(Duration::from_secs(2), sender.send_buffer_ref(&mut buffer))
            .await
            .unwrap_or_else(|_| panic!("{name}: send never finished"))
            .unwrap();

        let prefix = if matches!(protocol, SocketProtocol::ThrottledUdp { .. }) {
            0
        } else {
            4
        };
        let received = peer.receive(sent + prefix);
        assert_eq!(received.len(), sent + prefix, "{name}");

        // ... and the same size is accepted on receive.
        let mut pair = connected_pair(protocol).await;
        pair.sender.send_buffer_ref(&mut buffer).await.unwrap();
        let packet = tokio::time::timeout(Duration::from_secs(2), pair.receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("{name}: large packet not delivered"))
            .unwrap();
        assert_eq!(packet.buffer.len(), SIZE, "{name}");
    }
}
