// The bytes sent and accepted must not change: the server and headset are installed separately.
// The allocation and throughput tests only print (`--release -- --nocapture --test-threads=1`).
#![cfg(target_os = "linux")]

mod common;

use alvr_sockets::{SenderBuffer, VIDEO, VideoFrameHeaderPacket};
use common::*;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

struct CountingAllocator;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn allocation_counters() -> (u64, u64) {
    (
        ALLOCATIONS.load(Ordering::Relaxed),
        ALLOCATED_BYTES.load(Ordering::Relaxed),
    )
}

#[tokio::test]
async fn wire_bytes_sent() {
    for (name, protocol) in protocols() {
        let (peer, peer_port) = RawPeer::bind(&protocol);
        let socket = server_socket_against(protocol.clone(), peer_port, free_port()).await;
        let mut peer = peer.accept();

        let mut sender = socket
            .request_stream::<VideoFrameHeaderPacket>(VIDEO)
            .await
            .unwrap();
        let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, PAYLOAD_SIZE).unwrap();

        for packet_index in 0..2 {
            buffer
                .encode(&known_header())
                .unwrap()
                .extend_from_slice(&KNOWN_PAYLOAD);
            sender.send_buffer_ref(&mut buffer).await.unwrap();

            let expected = golden_wire_bytes(&protocol, packet_index);
            let received = peer.receive(expected.len());
            assert_eq!(received, expected, "{name}: packet {packet_index}");
        }
    }
}

#[tokio::test]
async fn wire_bytes_accepted() {
    for (name, protocol) in protocols() {
        let (peer, peer_port) = RawPeer::bind(&protocol);
        let local_port = free_port();
        let socket = server_socket_against(protocol.clone(), peer_port, local_port).await;
        let mut peer = peer.accept();

        let mut receiver = socket
            .subscribe_to_stream::<VideoFrameHeaderPacket>(VIDEO)
            .await
            .unwrap();
        let socket = Arc::new(socket);
        let receive_task = tokio::spawn({
            let socket = Arc::clone(&socket);
            async move { socket.receive_loop().await }
        });

        for packet_index in 0..2 {
            peer.send(
                &golden_wire_bytes(&protocol, packet_index),
                (LOCALHOST, local_port).into(),
            );

            let packet = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap_or_else(|_| panic!("{name}: packet {packet_index} not delivered"))
                .unwrap();
            let expected = known_header();
            assert_eq!(
                packet.header.tracking_frame_index,
                expected.tracking_frame_index
            );
            assert_eq!(packet.header.video_frame_index, expected.video_frame_index);
            assert_eq!(packet.header.sent_time, expected.sent_time);
            assert_eq!(packet.header.packet_counter, expected.packet_counter);
            assert_eq!(packet.header.frame_byte_size, expected.frame_byte_size);
            assert_eq!(packet.header.fec_index, expected.fec_index);
            assert_eq!(packet.header.fec_percentage, expected.fec_percentage);
            assert_eq!(&packet.buffer[..], &KNOWN_PAYLOAD, "{name}");
            assert!(!packet.had_packet_loss, "{name}: packet {packet_index}");
        }

        receive_task.abort();
    }
}

#[tokio::test]
async fn allocations_per_packet() {
    const BATCH: usize = 32;
    const ROUNDS: usize = 200;

    for (name, protocol) in protocols() {
        let mut pair = connected_pair(protocol).await;
        let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, PAYLOAD_SIZE).unwrap();
        let header = known_header();

        // Warm up: buffers and queues reach their steady size.
        for _ in 0..20 {
            send_and_receive_batch(&mut pair, &mut buffer, &header, BATCH).await;
        }

        // Send side only: the packets pile up in the receiving socket and queue.
        let before = allocation_counters();
        for _ in 0..BATCH {
            buffer.encode(&header).unwrap().resize(PAYLOAD_SIZE, 0x5a);
            pair.sender.send_buffer_ref(&mut buffer).await.unwrap();
        }
        let after_send = allocation_counters();
        receive_batch(&mut pair.receiver, BATCH).await;

        let before_both = allocation_counters();
        for _ in 0..ROUNDS {
            send_and_receive_batch(&mut pair, &mut buffer, &header, BATCH).await;
        }
        let after_both = allocation_counters();

        let packets = (BATCH * ROUNDS) as f64;
        println!(
            "ALLOC {name:14} send only: {:.3} allocs/packet | send+receive: {:.3} allocs/packet, {:.0} bytes/packet",
            (after_send.0 - before.0) as f64 / BATCH as f64,
            (after_both.0 - before_both.0) as f64 / packets,
            (after_both.1 - before_both.1) as f64 / packets,
        );
    }
}

#[tokio::test]
async fn loopback_throughput() {
    const BATCH: usize = 32;
    const ROUNDS: usize = 3000;

    for (name, protocol) in protocols() {
        let mut pair = connected_pair(protocol).await;
        let mut buffer = SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, PAYLOAD_SIZE).unwrap();
        let header = known_header();

        for _ in 0..100 {
            send_and_receive_batch(&mut pair, &mut buffer, &header, BATCH).await;
        }

        let mut best = f64::MAX;
        for _ in 0..5 {
            let start = Instant::now();
            for _ in 0..ROUNDS {
                send_and_receive_batch(&mut pair, &mut buffer, &header, BATCH).await;
            }
            let per_packet = start.elapsed().as_nanos() as f64 / (BATCH * ROUNDS) as f64;
            best = best.min(per_packet);
        }
        println!("SPEED {name:14} {best:.0} ns/packet (send + receive, best of 5)");
    }
}
