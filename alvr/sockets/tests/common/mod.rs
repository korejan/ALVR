// Shared test helpers: a raw peer that speaks the wire format by hand, and loopback socket pairs.
#![allow(dead_code)]

use alvr_session::{SocketBufferSize, SocketProtocol};
use alvr_sockets::{
    SenderBuffer, StreamReceiver, StreamSender, StreamSocket, StreamSocketBuilder, VIDEO,
    VideoFrameHeaderPacket,
};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};
use tokio::task::JoinHandle;

pub const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const PAYLOAD_SIZE: usize = 1400;

pub fn protocols() -> [(&'static str, SocketProtocol); 3] {
    [
        ("udp", SocketProtocol::Udp),
        (
            "throttled-udp",
            SocketProtocol::ThrottledUdp {
                bitrate_multiplier: 1.0,
            },
        ),
        ("tcp", SocketProtocol::Tcp),
    ]
}

pub fn is_tcp(protocol: &SocketProtocol) -> bool {
    matches!(protocol, SocketProtocol::Tcp)
}

// A port free for both UDP and TCP, below the ephemeral range (32768+) so nothing else takes it.
pub fn free_port() -> u16 {
    static NEXT_PORT: AtomicU16 = AtomicU16::new(20_000);
    loop {
        let port = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
        assert!(port < 32768, "no free port found");
        let address = (Ipv4Addr::UNSPECIFIED, port);
        if UdpSocket::bind(address).is_ok() && TcpListener::bind(address).is_ok() {
            return port;
        }
    }
}

// A fixed packet with values that take 1, 3, 5 and 9 bytes as varints.
pub fn known_header() -> VideoFrameHeaderPacket {
    VideoFrameHeaderPacket {
        tracking_frame_index: 7,
        video_frame_index: 300,
        sent_time: 0x0123_4567_89ab_cdef,
        packet_counter: 70_000,
        frame_byte_size: 208_000,
        fec_index: 250,
        fec_percentage: 5,
    }
}

pub const KNOWN_PAYLOAD: [u8; 8] = [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7];

// One packet as throttled UDP sends it; plain UDP and TCP prefix a 4 byte big-endian length.
pub fn golden_packet(packet_index: u32) -> Vec<u8> {
    let mut bytes = vec![0x00, 0x03]; // stream id (VIDEO), big endian
    bytes.extend_from_slice(&packet_index.to_be_bytes());
    bytes.push(7); // tracking_frame_index
    bytes.extend_from_slice(&[251, 0x2c, 0x01]); // video_frame_index = 300
    bytes.extend_from_slice(&[253, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01]); // sent_time
    bytes.extend_from_slice(&[252, 0x70, 0x11, 0x01, 0x00]); // packet_counter = 70000
    bytes.extend_from_slice(&[252, 0x80, 0x2c, 0x03, 0x00]); // frame_byte_size = 208000
    bytes.push(250); // fec_index
    bytes.push(5); // fec_percentage
    bytes.extend_from_slice(&KNOWN_PAYLOAD);
    bytes
}

pub fn framed(protocol: &SocketProtocol, packet: &[u8]) -> Vec<u8> {
    match protocol {
        SocketProtocol::ThrottledUdp { .. } => packet.to_vec(),
        _ => {
            let mut bytes = (packet.len() as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(packet);
            bytes
        }
    }
}

pub fn golden_wire_bytes(protocol: &SocketProtocol, packet_index: u32) -> Vec<u8> {
    framed(protocol, &golden_packet(packet_index))
}

pub enum RawPeer {
    Udp(UdpSocket),
    TcpListener(TcpListener),
    Tcp(TcpStream),
}

impl RawPeer {
    pub fn bind(protocol: &SocketProtocol) -> (Self, u16) {
        if is_tcp(protocol) {
            let listener = TcpListener::bind((LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            (RawPeer::TcpListener(listener), port)
        } else {
            let socket = UdpSocket::bind((LOCALHOST, 0)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let port = socket.local_addr().unwrap().port();
            (RawPeer::Udp(socket), port)
        }
    }

    // TCP only: take the connection the socket under test made.
    pub fn accept(self) -> Self {
        match self {
            RawPeer::TcpListener(listener) => {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream.set_nodelay(true).unwrap();
                RawPeer::Tcp(stream)
            }
            other => other,
        }
    }

    pub fn receive(&mut self, expected_len: usize) -> Vec<u8> {
        match self {
            RawPeer::Udp(socket) => {
                let mut buffer = vec![0; 65536];
                let size = socket.recv(&mut buffer).unwrap();
                buffer.truncate(size);
                buffer
            }
            RawPeer::Tcp(stream) => {
                let mut buffer = vec![0; expected_len];
                stream.read_exact(&mut buffer).unwrap();
                buffer
            }
            RawPeer::TcpListener(_) => unreachable!(),
        }
    }

    pub fn send(&mut self, bytes: &[u8], to: SocketAddr) {
        match self {
            RawPeer::Udp(socket) => {
                socket.send_to(bytes, to).unwrap();
            }
            RawPeer::Tcp(stream) => stream.write_all(bytes).unwrap(),
            RawPeer::TcpListener(_) => unreachable!(),
        }
    }
}

// The socket under test, playing the server ("connect to client") against a raw peer.
pub async fn server_socket_against(
    protocol: SocketProtocol,
    peer_port: u16,
    local_port: u16,
) -> StreamSocket {
    StreamSocketBuilder::connect_to_client(
        LOCALHOST,
        peer_port,
        local_port,
        protocol,
        2_000_000_000,
        SocketBufferSize::Default,
        SocketBufferSize::Default,
    )
    .await
    .unwrap()
}

pub fn spawn_receive_loop(socket: &Arc<StreamSocket>) -> JoinHandle<Result<(), String>> {
    let socket = Arc::clone(socket);
    tokio::spawn(async move { socket.receive_loop().await })
}

pub struct Pair {
    pub sender: StreamSender<VideoFrameHeaderPacket>,
    pub receiver: StreamReceiver<VideoFrameHeaderPacket>,
    pub sockets: (Arc<StreamSocket>, Arc<StreamSocket>),
}

// Two sockets under test over loopback: the "server" end sends video, the "client" end receives it.
pub async fn connected_pair(protocol: SocketProtocol) -> Pair {
    let client_port = free_port();
    let server_port = free_port();

    let builder = StreamSocketBuilder::listen_for_server(
        client_port,
        protocol.clone(),
        SocketBufferSize::Default,
        SocketBufferSize::Default,
    )
    .await
    .unwrap();

    let (server, client) = tokio::join!(
        server_socket_against(protocol, client_port, server_port),
        builder.accept_from_server(LOCALHOST, server_port),
    );
    let (server, client) = (Arc::new(server), Arc::new(client.unwrap()));

    let sender = server.request_stream(VIDEO).await.unwrap();
    let receiver = client.subscribe_to_stream(VIDEO).await.unwrap();
    spawn_receive_loop(&client);

    Pair {
        sender,
        receiver,
        sockets: (server, client),
    }
}

pub async fn send_and_receive_batch(
    pair: &mut Pair,
    buffer: &mut SenderBuffer<VideoFrameHeaderPacket>,
    header: &VideoFrameHeaderPacket,
    batch: usize,
) {
    for _ in 0..batch {
        buffer.encode(header).unwrap().resize(PAYLOAD_SIZE, 0x5a);
        pair.sender.send_buffer_ref(buffer).await.unwrap();
    }
    receive_batch(&mut pair.receiver, batch).await;
}

pub async fn receive_batch(receiver: &mut StreamReceiver<VideoFrameHeaderPacket>, batch: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..batch {
            let packet = receiver.recv().await.unwrap();
            assert_eq!(packet.buffer.len(), PAYLOAD_SIZE);
            assert!(!packet.had_packet_loss);
        }
    })
    .await
    .expect("the end of a batch was lost on loopback");
}
