// Failing sends must each return an error, not panic, and leave the reusable buffer intact.
#![cfg(target_os = "linux")]

use alvr_session::{SocketBufferSize, SocketProtocol};
use alvr_sockets::{SenderBuffer, StreamSocketBuilder, VIDEO, VideoFrameHeaderPacket};
use std::net::{IpAddr, Ipv4Addr};

#[tokio::test]
async fn repeated_udp_send_errors_do_not_panic() {
    // Sending to the broadcast address without SO_BROADCAST fails with EACCES on every attempt.
    let socket = StreamSocketBuilder::connect_to_client(
        IpAddr::V4(Ipv4Addr::BROADCAST),
        9,
        0,
        SocketProtocol::Udp,
        0,
        SocketBufferSize::Default,
        SocketBufferSize::Default,
    )
    .await
    .unwrap();

    let mut sender = socket
        .request_stream::<VideoFrameHeaderPacket>(VIDEO)
        .await
        .unwrap();
    let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, 1400).unwrap();

    for _ in 0..3 {
        buffer
            .encode(&VideoFrameHeaderPacket::default())
            .unwrap()
            .extend_from_slice(&[0; 1400]);
        assert!(sender.send_buffer_ref(&mut buffer).await.is_err());
        assert!(buffer.len() > 1400);
    }
}
