// The decoder must refuse a string or list length far beyond the packet (allocating it aborts the
// process), without changing what is written on the wire or rejecting anything real.

use alvr_sockets::{
    BINCODE_CONFIG, ClientConfigPacket, ClientControlPacket, ClientHandshakePacket,
    HandshakePacket, ServerControlPacket, TimeSyncPacket,
};

// "a string follows, 2^46 bytes long" in the standard varint encoding
fn huge_length() -> Vec<u8> {
    let mut bytes = vec![253];
    bytes.extend_from_slice(&(1u64 << 46).to_le_bytes());
    bytes
}

#[test]
fn hostile_lengths_are_an_error() {
    let length = huge_length();

    assert!(bincode::serde::decode_from_slice::<String, _>(&length, BINCODE_CONFIG).is_err());
    assert!(bincode::serde::decode_from_slice::<Vec<u8>, _>(&length, BINCODE_CONFIG).is_err());
    assert!(bincode::serde::decode_from_slice::<Vec<f32>, _>(&length, BINCODE_CONFIG).is_err());

    // The discovery packet any device can send: variant 0 (client), then its first string.
    let mut handshake = vec![0];
    handshake.extend_from_slice(&length);
    assert!(
        bincode::serde::decode_from_slice::<HandshakePacket, _>(&handshake, BINCODE_CONFIG)
            .is_err()
    );

    // Control packets: variant 9 of the client packet and variants 4 and 5 of the server packet
    // carry a string or a byte list.
    for variant in [4u8, 5] {
        let mut packet = vec![variant];
        packet.extend_from_slice(&length);
        assert!(
            bincode::serde::decode_from_slice::<ServerControlPacket, _>(&packet, BINCODE_CONFIG)
                .is_err()
        );
    }
    let mut packet = vec![9u8];
    packet.extend_from_slice(&length);
    assert!(
        bincode::serde::decode_from_slice::<ClientControlPacket, _>(&packet, BINCODE_CONFIG)
            .is_err()
    );
}

#[test]
fn encoding_is_unchanged() {
    let unlimited = bincode::config::standard();

    let handshake = HandshakePacket::Client(ClientHandshakePacket {
        alvr_name: "ALVR".into(),
        version: "18.30.0".parse().unwrap(),
        device_name: "Quest Pro".into(),
        hostname: "1234.client.alvr".into(),
        reserved1: "x".repeat(300),
        reserved2: String::new(),
    });
    assert_eq!(
        bincode::serde::encode_to_vec(&handshake, unlimited).unwrap(),
        bincode::serde::encode_to_vec(&handshake, BINCODE_CONFIG).unwrap()
    );

    let time_sync = ServerControlPacket::TimeSync(TimeSyncPacket {
        server_time: u64::MAX,
        client_time: 70_000,
        packets_lost_total: 300,
        ..Default::default()
    });
    assert_eq!(
        bincode::serde::encode_to_vec(&time_sync, unlimited).unwrap(),
        bincode::serde::encode_to_vec(&time_sync, BINCODE_CONFIG).unwrap()
    );
}

#[test]
fn large_real_packets_still_decode() {
    // The session description is the largest thing sent (tens of kilobytes); 4 MiB is far above
    // it and half of the largest frame the control socket accepts.
    let config = ClientConfigPacket {
        session_desc: "s".repeat(4 * 1024 * 1024),
        dashboard_url: "http://192.168.0.2:8082".into(),
        eye_resolution_width: 2144,
        eye_resolution_height: 2208,
        fps: 90.0,
        game_audio_sample_rate: 48_000,
        reserved: String::new(),
        server_version: Some("18.30.0".parse().unwrap()),
    };
    // written by a build without the guard
    let bytes = bincode::serde::encode_to_vec(&config, bincode::config::standard()).unwrap();

    let (decoded, read) =
        bincode::serde::decode_from_slice::<ClientConfigPacket, _>(&bytes, BINCODE_CONFIG).unwrap();
    assert_eq!(read, bytes.len());
    assert_eq!(decoded.session_desc.len(), config.session_desc.len());

    // A large but real packet (1 MiB) still decodes.
    let mesh = ClientControlPacket::Reserved("r".repeat(1024 * 1024));
    let bytes = bincode::serde::encode_to_vec(&mesh, bincode::config::standard()).unwrap();
    assert!(
        bincode::serde::decode_from_slice::<ClientControlPacket, _>(&bytes, BINCODE_CONFIG).is_ok()
    );
}
