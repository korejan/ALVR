use super::{LENGTH_PREFIX_SIZE, PacketQueues, ReceiveLog};
use crate::{LOCAL_IP, Ldc};
use alvr_common::prelude::*;
use alvr_session::SocketBufferSize;
use futures::StreamExt;
use std::{io, net::IpAddr, sync::Arc};
use tokio::{
    io::AsyncWriteExt,
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Mutex,
};
use tokio_util::codec::FramedRead;

// Largest packet that is sent or accepted. Receiving a larger one closes the connection.
const MAX_PACKET_SIZE: usize = 8 * 1024 * 1024;

// None once a packet could not be written completely.
pub type TcpStreamSendSocket = Arc<Mutex<Option<OwnedWriteHalf>>>;
pub type TcpStreamReceiveSocket = FramedRead<OwnedReadHalf, Ldc>;

fn split(socket: TcpStream) -> (TcpStreamSendSocket, TcpStreamReceiveSocket) {
    let (receive_half, send_half) = socket.into_split();
    let codec = Ldc::builder().max_frame_length(MAX_PACKET_SIZE).new_codec();
    (
        Arc::new(Mutex::new(Some(send_half))),
        FramedRead::new(receive_half, codec),
    )
}

/// Send one packet, starting with the length prefix (see `SenderBuffer`). The peer cannot resync
/// after half a packet, so a failed or cancelled write drops `send_half`, closing the sending side.
pub async fn send(socket: &TcpStreamSendSocket, packet: &[u8]) -> io::Result<()> {
    if packet.len() > LENGTH_PREFIX_SIZE + MAX_PACKET_SIZE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut socket = socket.lock().await;
    let mut send_half = socket.take().ok_or(io::ErrorKind::NotConnected)?;
    send_half.write_all(packet).await?;
    *socket = Some(send_half);
    Ok(())
}

pub async fn bind(
    port: u16,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> StrResult<TcpListener> {
    let socket = TcpListener::bind((LOCAL_IP, port)).await.map_err(err!())?;
    let socket = socket2::Socket::from(socket.into_std().map_err(err!())?);

    apply_socket_options(&socket, send_buffer_bytes, recv_buffer_bytes);

    TcpListener::from_std(socket.into()).map_err(err!())
}

fn apply_socket_options(
    socket: &socket2::Socket,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) {
    super::apply_socket_options(socket, send_buffer_bytes, recv_buffer_bytes);
    if let Err(e) = socket.set_tcp_nodelay(true) {
        warn!("Could not disable send batching (TCP_NODELAY) on the stream socket: {e}");
    }
}

pub async fn accept_from_server(
    listener: TcpListener,
    server_ip: IpAddr,
) -> StrResult<(TcpStreamSendSocket, TcpStreamReceiveSocket)> {
    // Anything on the network can connect: non-server connections are closed and the wait goes on.
    let socket = loop {
        let (socket, address) = trace_err!(listener.accept().await)?;
        if address.ip() == server_ip {
            break socket;
        }
        warn!("Ignoring a stream connection from {address}: the server is {server_ip}");
    };

    trace_err!(socket.set_nodelay(true))?;
    Ok(split(socket))
}

pub async fn connect_to_client(
    client_ip: IpAddr,
    port: u16,
    send_buffer_bytes: SocketBufferSize,
    recv_buffer_bytes: SocketBufferSize,
) -> StrResult<(TcpStreamSendSocket, TcpStreamReceiveSocket)> {
    let socket = TcpStream::connect((client_ip, port))
        .await
        .map_err(err!())?;
    let socket = socket2::Socket::from(socket.into_std().map_err(err!())?);

    apply_socket_options(&socket, send_buffer_bytes, recv_buffer_bytes);

    Ok(split(TcpStream::from_std(socket.into()).map_err(err!())?))
}

pub async fn receive_loop(
    mut socket: TcpStreamReceiveSocket,
    packet_queues: &PacketQueues,
) -> StrResult {
    let log = ReceiveLog::default();

    // Unlike with UDP datagrams, an error means the byte stream is broken, so it ends the loop.
    while let Some(maybe_packet) = socket.next().await {
        let packet = trace_err!(maybe_packet)?;
        super::dispatch(packet_queues, packet, &log)?;
    }

    Ok(())
}
