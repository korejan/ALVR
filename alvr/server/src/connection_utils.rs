use alvr_common::{ALVR_NAME, prelude::*};
use alvr_session::ServerEvent;
use alvr_sockets::{
    BINCODE_CONFIG, CONTROL_PORT, ClientHandshakePacket, HandshakePacket, LOCAL_IP,
    MAX_HANDSHAKE_PACKET_SIZE_BYTES, ServerHandshakePacket,
};
use std::{
    collections::HashMap,
    future::Future,
    net::IpAddr,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

// Of each problem. Clients announce themselves every second: a few must not hide each other.
const MAX_REPORTS_PER_SECOND: u32 = 5;

// client_found_cb: returns true if client is trusted, false otherwise
pub async fn search_client_loop<F: Future<Output = bool>>(
    client_found_cb: impl Fn(ClientHandshakePacket) -> F,
) -> StrResult<(IpAddr, ClientHandshakePacket)> {
    // use naked UdpSocket + [u8] packet buffer to have more control over datagram data
    let handshake_socket = trace_err!(UdpSocket::bind((LOCAL_IP, CONTROL_PORT)).await)?;

    let mut packet_buffer = [0u8; MAX_HANDSHAKE_PACKET_SIZE_BYTES];

    // Unusable clients are reported and skipped: another device must not end the search for ours.
    // Nor flood the log: anything on the network can send these packets.
    let mut reports = HashMap::new();
    let mut report = |event, problem: &'static str| {
        let (start, count) = reports.entry(problem).or_insert((Instant::now(), 0));
        if start.elapsed() >= Duration::from_secs(1) {
            (*start, *count) = (Instant::now(), 0);
        }
        if *count < MAX_REPORTS_PER_SECOND {
            *count += 1;
            alvr_session::log_event(event);
            warn!("{problem}");
        }
    };

    loop {
        let (handshake_packet_size, client_address) =
            match handshake_socket.recv_from(&mut packet_buffer).await {
                Ok(pair) => pair,
                Err(e) => {
                    break fmt_e!("Error receiving handshake packet: {e}");
                }
            };

        let packet_bytes = &packet_buffer[..handshake_packet_size];

        let handshake_packet = if let Ok((HandshakePacket::Client(packet), _)) =
            bincode::serde::decode_from_slice(packet_bytes, BINCODE_CONFIG)
        {
            packet
        } else if packet_bytes.starts_with(b"\x01ALVR") {
            report(
                ServerEvent::ClientFoundWrongVersion("v11 or previous".into()),
                "ALVR client version is too old!",
            );
            continue;
        } else if packet_bytes.starts_with(b"ALVR") {
            report(
                ServerEvent::ClientFoundWrongVersion("v12.x.x - v13.x.x".into()),
                "ALVR client version is too old!",
            );
            continue;
        } else {
            debug!("Found unrelated packet during client discovery");
            continue;
        };

        if handshake_packet.alvr_name != ALVR_NAME {
            report(
                ServerEvent::ClientFoundInvalid,
                "Error while identifying client",
            );
            continue;
        }

        if !alvr_common::is_version_compatible(&handshake_packet.version) {
            let response_bytes = trace_err!(bincode::serde::encode_to_vec(
                HandshakePacket::Server(ServerHandshakePacket::IncompatibleVersions),
                BINCODE_CONFIG
            ))?;
            handshake_socket
                .send_to(&response_bytes, client_address)
                .await
                .ok();

            report(
                ServerEvent::ClientFoundWrongVersion(handshake_packet.version.to_string()),
                "Found ALVR client with incompatible version",
            );
            continue;
        }

        if !client_found_cb(handshake_packet.clone()).await {
            let response_bytes = trace_err!(bincode::serde::encode_to_vec(
                HandshakePacket::Server(ServerHandshakePacket::ClientUntrusted),
                BINCODE_CONFIG
            ))?;

            handshake_socket
                .send_to(&response_bytes, client_address)
                .await
                .ok();
        } else {
            break Ok((client_address.ip(), handshake_packet));
        }
    }
}
