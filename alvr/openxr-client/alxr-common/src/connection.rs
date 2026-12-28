use crate::{
    ALXRTrackingSpace_StageRefSpace, APP_CONFIG, BATTERY_SENDER, INPUT_SENDER, TIME_SYNC_SENDER,
    TimeSync, USER_PRESENCE_SENDER, VIDEO_ERROR_REPORT_SENDER, VIEWS_CONFIG_SENDER, VideoFrame,
    connection_utils::{self, ConnectionError},
    video_backlog::VideoBacklog,
};
use alvr_common::{ALVR_NAME, ALVR_VERSION, prelude::*};
use alvr_session::SessionDesc;
use alvr_sockets::{
    AUDIO, CONTROL_SILENCE_TIMEOUT, ClientConfigPacket, ClientControlPacket, ClientHandshakePacket,
    ControlBuffer, ControlBufferMut, HANDSHAKE_STEP_TIMEOUT, HAPTICS, Haptics, HeadsetInfoPacket,
    INPUT, Input, PeerType, PrivateIdentity, ProtoControlSocket, SenderBuffer, ServerControlPacket,
    ServerHandshakePacket, StreamSocketBuilder, VIDEO, VideoFrameHeaderPacket, spawn_cancelable,
};

use futures::future::BoxFuture;
use glam::Vec2;
use serde_json as json;
use settings_schema::Switch;
use std::{
    future,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc as tmpsc, oneshot},
    time::{self, Instant},
};

use crate::audio;

const INITIAL_MESSAGE: &str = "Searching for server...\n(open ALVR on your PC)";
const NETWORK_UNREACHABLE_MESSAGE: &str = "Cannot connect to the internet";
const CLIENT_UNTRUSTED_MESSAGE: &str = "On the PC, click \"Trust\"\nnext to the client entry";
const INCOMPATIBLE_VERSIONS_MESSAGE: &str = concat!(
    "Server and client have\n",
    "incompatible types.\n",
    "Please update either the app\n",
    "on the PC or on the headset"
);
const STREAM_STARTING_MESSAGE: &str = "The stream will begin soon\nPlease wait...";
const SERVER_RESTART_MESSAGE: &str = "The server is restarting\nPlease wait...";
const SERVER_DISCONNECTED_MESSAGE: &str = "The server has disconnected.";

const CONTROL_CONNECT_RETRY_PAUSE: Duration = Duration::from_millis(500);
const RETRY_CONNECT_MIN_INTERVAL: Duration = Duration::from_secs(1);
const PLAYSPACE_SYNC_INTERVAL: Duration = Duration::from_millis(500);
const NETWORK_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
const CLEANUP_PAUSE: Duration = Duration::from_millis(500);

// close stream on Drop (manual disconnection or execution canceling)
struct StreamCloseGuard;

impl Drop for StreamCloseGuard {
    fn drop(&mut self) {
        // Whichever way the stream ends, the engine has to leave the video stream.
        unsafe { crate::alxr_on_server_disconnect() };
    }
}

/*
fn set_loading_message(
    java_vm: &JavaVM,
    activity_ref: &GlobalRef,
    hostname: &str,
    message: &str,
) -> StrResult {
    let message = format!(
        "ALVR v{}\nhostname: {}\n \n{}",
        ALVR_VERSION.to_string(),
        hostname,
        message
    );

    // Note: env = java_vm.attach_current_thread() cannot be saved into a variable because it is
    // not Send (compile error). This makes sense since tokio could move the execution of this
    // task to another thread at any time, and env is valid only within a specific thread. For
    // the same reason, other jni objects cannot be made into variables and the arguments must
    // be created inline within the call_method() call
    trace_err!(trace_err!(java_vm.attach_current_thread())?.call_method(
        activity_ref,
        "setLoadingMessage",
        "(Ljava/lang/String;)V",
        &[trace_err!(trace_err!(java_vm.attach_current_thread())?.new_string(message))?.into()],
    ))?;

    Ok(())
}
*/

// The first keyframe is asked for again at this interval until it has arrived (it can be lost in
// a burst at the start of the stream).
const FIRST_IDR_RETRY_MS: u32 = 2000;

// Waits until the next keyframe request is due, counted from the last one sent.
async fn next_idr_request(last_sent: Option<Instant>) {
    let min_interval_ms = &crate::IDR_REQUEST_MIN_INTERVAL_MS;
    loop {
        let mut wait_ms = min_interval_ms.load(Ordering::Relaxed);
        if crate::WAITING_NEXT_IDR.load(Ordering::Relaxed) {
            wait_ms = wait_ms.min(FIRST_IDR_RETRY_MS);
        }
        let wait = Duration::from_millis(wait_ms.into());
        match (wait_ms, last_sent) {
            (u32::MAX, _) => crate::IDR_REQUEST_NOTIFIER.notified().await,
            (_, Some(last)) if last.elapsed() < wait => tokio::select! {
                _ = time::sleep_until(last + wait) => {}
                // A request with a shorter interval cuts the wait short.
                _ = crate::IDR_REQUEST_NOTIFIER.notified() => {}
            },
            _ => break,
        }
    }
    // A request made just now is covered by the one about to be sent.
    min_interval_ms.store(u32::MAX, Ordering::Relaxed);
}

async fn connection_pipeline(
    headset_info: &HeadsetInfoPacket,
    device_name: String,
    private_identity: &PrivateIdentity,
    //java_vm: Arc<JavaVM>,
    //activity_ref: Arc<GlobalRef>,
    //nal_class_ref: Arc<GlobalRef>,
) -> StrResult {
    let hostname = &private_identity.hostname;

    let handshake_packet = ClientHandshakePacket {
        alvr_name: ALVR_NAME.into(),
        version: ALVR_VERSION.clone(),
        device_name,
        hostname: hostname.clone(),
        reserved1: "".into(),
        reserved2: "".into(),
    };

    println!("host_name: {0}", handshake_packet.version);

    // Goes on after an answer: that server may not be the one that connects.
    let announce = async {
        loop {
            match connection_utils::announce_client_loop(handshake_packet.clone()).await {
                Ok(ConnectionError::ServerMessage(message)) => {
                    info!("Server response: {:?}", message);
                    println!("Server response: {:?}", message);
                    let message_str = match message {
                        ServerHandshakePacket::ClientUntrusted => CLIENT_UNTRUSTED_MESSAGE,
                        ServerHandshakePacket::IncompatibleVersions => {
                            INCOMPATIBLE_VERSIONS_MESSAGE
                        }
                    };
                    //set_loading_message(&*java_vm, &*activity_ref, hostname, message_str)?;
                    println!("{0}", message_str);
                }
                Ok(ConnectionError::NetworkUnreachable) => {
                    info!("Network unreachable");
                    println!("Network unreachable");
                    //set_loading_message(
                    //     &*java_vm,
                    //     &*activity_ref,
                    //     hostname,
                    //     NETWORK_UNREACHABLE_MESSAGE,
                    // )?;
                    println!("{0}", NETWORK_UNREACHABLE_MESSAGE);
                    time::sleep(RETRY_CONNECT_MIN_INTERVAL).await;

                    // set_loading_message(
                    //     &*java_vm,
                    //     &*activity_ref,
                    //     &private_identity.hostname,
                    //     INITIAL_MESSAGE,
                    // )
                    // .ok();
                    println!("{0}", INITIAL_MESSAGE);
                    continue;
                }
                // Also a packet that is too large (Windows) or a network that goes away (Android).
                Err(e) => warn!("Announcing the client failed: {e}"),
            }
            time::sleep(RETRY_CONNECT_MIN_INTERVAL).await;
        }
    };
    let (mut proto_socket, server_ip) = tokio::select! {
        _ = announce => unreachable!(),
        pair = async {
            loop {
                if let Ok(pair) = ProtoControlSocket::connect_to(PeerType::Server).await {
                    break pair;
                }

                time::sleep(CONTROL_CONNECT_RETRY_PAUSE).await;
            }
        } => pair
    };

    let microphone_sample_rate = audio::get_input_sample_rate();
    let mut headset_info = headset_info.clone();
    headset_info.microphone_sample_rate = microphone_sample_rate.as_ref().copied().unwrap_or(0);
    println!(
        "Microphone sample rate: {}",
        headset_info.microphone_sample_rate
    );

    trace_err!(proto_socket.send(&(headset_info, server_ip)).await)?;
    let config_packet = proto_socket
        .recv_timeout::<ClientConfigPacket>(HANDSHAKE_STEP_TIMEOUT)
        .await
        .map_err(|e| format!("Error while waiting for the stream configuration: {e}"))?;

    let server_on_same_host = proto_socket.is_peer_on_same_host()?;
    let (control_sender, mut control_receiver) = proto_socket.split();
    let control_sender = Arc::new(Mutex::new(control_sender));

    match control_receiver.recv_timeout(HANDSHAKE_STEP_TIMEOUT).await {
        Ok(ServerControlPacket::StartStream) => {
            info!("Stream starting");
            // set_loading_message(
            //     &*java_vm,
            //     &*activity_ref,
            //     &hostname,
            //     STREAM_STARTING_MESSAGE,
            // )?;
            println!("{0}", STREAM_STARTING_MESSAGE);
        }
        Ok(ServerControlPacket::Restarting) => {
            info!("Server restarting");
            //set_loading_message(&*java_vm, &*activity_ref, hostname, SERVER_RESTART_MESSAGE)?;
            println!("{0}", SERVER_RESTART_MESSAGE);
            return Ok(());
        }
        Err(e) => {
            info!(
                "Server disconnected before the stream started. Cause: {}",
                e
            );
            println!(
                "Server disconnected before the stream started. Cause: {}",
                e
            );
            // set_loading_message(
            //     &*java_vm,
            //     &*activity_ref,
            //     hostname,
            //     SERVER_DISCONNECTED_MESSAGE,
            // )?;
            println!("{0}", SERVER_DISCONNECTED_MESSAGE);
            return Ok(());
        }
        _ => {
            info!("Unexpected packet");
            println!("Unexpected packet");
            //set_loading_message(&*java_vm, &*activity_ref, hostname, "Unexpected packet")?;
            return Ok(());
        }
    }

    let settings = {
        let mut session_desc = SessionDesc::default();
        session_desc.merge_from_json(&trace_err!(json::from_str(&config_packet.session_desc))?)?;
        session_desc.to_settings()
    };

    let stream_socket_builder = StreamSocketBuilder::listen_for_server(
        alvr_sockets::client_stream_port(settings.connection.stream_port, server_on_same_host),
        settings.connection.stream_protocol,
        settings.connection.client_send_buffer_bytes,
        settings.connection.client_recv_buffer_bytes,
    )
    .await?;

    if let Err(e) = control_sender
        .lock()
        .await
        .send(&ClientControlPacket::StreamReady)
        .await
    {
        info!("Server disconnected. Cause: {}", e);
        println!("Server disconnected. Cause: {}", e);
        // set_loading_message(
        //     &*java_vm,
        //     &*activity_ref,
        //     hostname,
        //     SERVER_DISCONNECTED_MESSAGE,
        // )?;
        return Ok(());
    }
    println!("StreamReady");

    let stream_socket = tokio::select! {
        res = stream_socket_builder.accept_from_server(
            server_ip,
            settings.connection.stream_port,
        ) => res?,
        _ = time::sleep(Duration::from_secs(5)) => {
            println!("Timeout while setting up streams");
            return fmt_e!("Timeout while setting up streams");
        }
    };
    let stream_socket = Arc::new(stream_socket);
    info!("Connected to server");
    println!("Connected to server");

    let _stream_guard = StreamCloseGuard;

    // trace_err!(trace_err!(java_vm.attach_current_thread())?.call_method(
    //     &*activity_ref,
    //     "setDarkMode",
    //     "(Z)V",
    //     &[settings.extra.client_dark_mode.into()],
    // ))?;

    // create this before initializing the stream on cpp side
    let (views_config_sender, mut views_config_receiver) = tmpsc::unbounded_channel();
    *VIEWS_CONFIG_SENDER.lock() = Some(views_config_sender);
    let (battery_sender, mut battery_receiver) = tmpsc::unbounded_channel();
    *BATTERY_SENDER.lock() = Some(battery_sender);
    let (user_presence_sender, mut user_presence_receiver) = tmpsc::unbounded_channel();
    *USER_PRESENCE_SENDER.lock() = Some(user_presence_sender);

    // assert!((config_packet.eye_resolution_width % headset_info.recommended_eye_width) == 0);
    // assert!((config_packet.eye_resolution_height % headset_info.recommended_eye_height) == 0);
    println!(
        "selected eye resolution: w:{0} h:{1}",
        config_packet.eye_resolution_width, config_packet.eye_resolution_height
    );
    //println!("setting display refresh to {0}Hz", config_packet.fps);

    let tracking_clientside_prediction = match &settings.headset.controllers {
        Switch::Enabled(controllers) => controllers.clientside_prediction,
        Switch::Disabled => false,
    };

    unsafe {
        crate::alxr_set_stream_config(crate::ALXRStreamConfig {
            trackingSpaceType: ALXRTrackingSpace_StageRefSpace,
            renderConfig: crate::ALXRRenderConfig {
                eyeWidth: config_packet.eye_resolution_width,
                eyeHeight: config_packet.eye_resolution_height,
                refreshRate: config_packet.fps,

                foveationCenterSizeX: if let Switch::Enabled(foveation_vars) =
                    &settings.video.foveated_rendering
                {
                    foveation_vars.center_size_x
                } else {
                    3_f32 / 5_f32
                },
                foveationCenterSizeY: if let Switch::Enabled(foveation_vars) =
                    &settings.video.foveated_rendering
                {
                    foveation_vars.center_size_y
                } else {
                    2_f32 / 5_f32
                },
                foveationCenterShiftX: if let Switch::Enabled(foveation_vars) =
                    &settings.video.foveated_rendering
                {
                    foveation_vars.center_shift_x
                } else {
                    2_f32 / 5_f32
                },
                foveationCenterShiftY: if let Switch::Enabled(foveation_vars) =
                    &settings.video.foveated_rendering
                {
                    foveation_vars.center_shift_y
                } else {
                    1_f32 / 10_f32
                },
                foveationEdgeRatioX: if let Switch::Enabled(foveation_vars) =
                    &settings.video.foveated_rendering
                {
                    foveation_vars.edge_ratio_x
                } else {
                    2_f32
                },
                foveationEdgeRatioY: if let Switch::Enabled(foveation_vars) =
                    &settings.video.foveated_rendering
                {
                    foveation_vars.edge_ratio_y
                } else {
                    2_f32
                },
                enableFoveation: matches!(settings.video.foveated_rendering, Switch::Enabled(_)),
            },
            decoderConfig: crate::ALXRDecoderConfig {
                codecType: settings.video.codec as crate::ALXRCodecType,
                cpuThreadCount: APP_CONFIG.decoder_thread_count,
                enableFEC: settings.connection.enable_fec,
                realtimePriority: settings.video.client_request_realtime_decoder,
            },
            clientPrediction: tracking_clientside_prediction,
        });
    }

    // trace_err!(trace_err!(java_vm.attach_current_thread())?.call_method(
    //     &*activity_ref,
    //     "onServerConnected",
    //     "(FIZLjava/lang/String;)V",
    //     &[
    //         config_packet.fps.into(),
    //         (matches!(settings.video.codec, CodecType::HEVC) as i32).into(),
    //         settings.video.client_request_realtime_decoder.into(),
    //         trace_err!(trace_err!(java_vm.attach_current_thread())?
    //             .new_string(config_packet.dashboard_url))?
    //         .into()
    //     ],
    // ))?;

    // setup stream loops

    let input_send_loop = {
        let mut socket_sender = stream_socket.request_stream(INPUT).await?;
        async move {
            let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();
            *INPUT_SENDER.lock() = Some(data_sender);

            let mut buffer = SenderBuffer::<Input>::new(INPUT, 0)?;
            while let Some(input) = data_receiver.recv().await {
                buffer.encode(&input)?;
                socket_sender.send_buffer_ref(&mut buffer).await.ok();
            }

            Ok(())
        }
    };

    let time_sync_send_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();
            *TIME_SYNC_SENDER.lock() = Some(data_sender);

            let mut buffer = ControlBufferMut::<ClientControlPacket>::new()?;
            while let Some(time_sync) = data_receiver.recv().await {
                buffer.encode(&ClientControlPacket::TimeSync(time_sync))?;
                control_sender
                    .lock()
                    .await
                    .send_buffer_mut(&mut buffer)
                    .await
                    .ok();
            }

            Ok(())
        }
    };

    let video_error_report_send_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();
            *VIDEO_ERROR_REPORT_SENDER.lock() = Some(data_sender);

            let video_error_report_msg = ControlBuffer::<ClientControlPacket>::encoded(
                &ClientControlPacket::VideoErrorReport,
            )?;
            while let Some(()) = data_receiver.recv().await {
                control_sender
                    .lock()
                    .await
                    .send_buffer(&video_error_report_msg)
                    .await
                    .ok();
            }

            Ok(())
        }
    };

    let views_config_send_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let mut buffer = ControlBufferMut::<ClientControlPacket>::new()?;
            while let Some(config) = views_config_receiver.recv().await {
                buffer.encode(&ClientControlPacket::ViewsConfig(config))?;
                control_sender
                    .lock()
                    .await
                    .send_buffer_mut(&mut buffer)
                    .await
                    .ok();
            }

            Ok(())
        }
    };

    let battery_send_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let mut buffer = ControlBufferMut::<ClientControlPacket>::new()?;
            while let Some(packet) = battery_receiver.recv().await {
                buffer.encode(&ClientControlPacket::Battery(packet))?;
                control_sender
                    .lock()
                    .await
                    .send_buffer_mut(&mut buffer)
                    .await
                    .ok();
            }

            Ok(())
        }
    };

    let user_presence_send_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let mut buffer = ControlBufferMut::<ClientControlPacket>::new()?;
            while let Some(packet) = user_presence_receiver.recv().await {
                buffer.encode(&ClientControlPacket::UserPresence(packet))?;
                control_sender
                    .lock()
                    .await
                    .send_buffer_mut(&mut buffer)
                    .await
                    .ok();
            }

            Ok(())
        }
    };

    let (video_stream_end, mut video_stream_ended) = oneshot::channel::<()>();
    let video_receive_loop = {
        let mut receiver = stream_socket
            .subscribe_to_stream::<VideoFrameHeaderPacket>(VIDEO)
            .await?;
        let fec_enabled = settings.connection.enable_fec;
        async move {
            let mut backlog = VideoBacklog::new(fec_enabled);
            loop {
                // Once the stream has ended, nothing more goes to the decoder.
                let packet = tokio::select! {
                    biased;
                    _ = &mut video_stream_ended => return Ok(()),
                    packet = receiver.recv() => packet?,
                };

                if backlog.fell_behind(&packet.header, receiver.backlog(), std::time::Instant::now)
                {
                    let discarded = receiver.discard_backlog();
                    warn!("Video decoding fell behind: dropped {discarded} packets");
                    continue;
                }

                // Dropped locally, not a network loss, so it must not raise loss stats or FEC.
                // Requested here, not when dropping: the keyframe then surely follows this packet.
                if packet.dropped_unread {
                    unsafe { crate::alxr_on_video_packets_skipped() };
                    crate::request_idr(0);
                } else if !fec_enabled {
                    // Without FEC nothing downstream notices a gap (the FEC queue does otherwise).

                    // A late or duplicated frame is older than one already given to the decoder.
                    if packet.is_late {
                        continue;
                    }
                    // The same report as for a frame FEC could not repair: the server answers
                    // it with a keyframe, no more often than its keyframe interval allows.
                    if packet.had_packet_loss {
                        crate::video_error_report_send();
                    }
                }

                let header = VideoFrame {
                    type_: 9, // ALVR_PACKET_TYPE_VIDEO_FRAME
                    packetCounter: packet.header.packet_counter,
                    trackingFrameIndex: packet.header.tracking_frame_index,
                    videoFrameIndex: packet.header.video_frame_index,
                    sentTime: packet.header.sent_time,
                    frameByteSize: packet.header.frame_byte_size,
                    fecIndex: packet.header.fec_index,
                    fecPercentage: packet.header.fec_percentage,
                };
                unsafe {
                    crate::alxr_on_video_packet(
                        &header,
                        packet.buffer.as_ptr(),
                        packet.buffer.len() as _,
                    );
                }
            }
        }
    };

    let haptics_receive_loop = {
        let mut receiver = stream_socket
            .subscribe_to_stream::<Haptics>(HAPTICS)
            .await?;
        async move {
            loop {
                let packet = receiver.recv().await?.header;

                if !packet.amplitude.is_finite() || packet.amplitude < 0.0 {
                    continue;
                }

                unsafe {
                    crate::alxr_on_haptics_feedback(
                        packet.path,
                        packet.duration.as_secs_f32(),
                        packet.frequency,
                        packet.amplitude,
                    )
                };
            }
        }
    };

    let playspace_sync_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let mut buffer = ControlBufferMut::<ClientControlPacket>::new()?;
            loop {
                let guardian_data = unsafe { crate::alxr_get_guardian_data() };

                if guardian_data.shouldSync {
                    buffer.encode(&ClientControlPacket::PlayspaceSync(Vec2::new(
                        guardian_data.areaWidth,
                        guardian_data.areaHeight,
                    )))?;
                    control_sender
                        .lock()
                        .await
                        .send_buffer_mut(&mut buffer)
                        .await
                        .ok();
                }

                time::sleep(PLAYSPACE_SYNC_INTERVAL).await;
            }
        }
    };

    let game_audio_loop: BoxFuture<_> = if let Switch::Enabled(_desc) = settings.audio.game_audio {
        if config_packet.game_audio_sample_rate < 8000 {
            // The server is using a sample rate that won't work and will likely crash us
            // We can't report errors clearly yet, so skip running audio so people who
            // update their copy of ALXR don't suddenly start getting crashes.
            println!("ALVR server chose an invalid audio sample rate. Disabling audio playback.");
            Box::pin(future::pending())
        } else {
            let game_audio_receiver = stream_socket.subscribe_to_stream(AUDIO).await?;
            Box::pin(audio::game_audio_loop(
                config_packet.game_audio_sample_rate,
                _desc.config,
                game_audio_receiver,
            ))
        }
    } else {
        Box::pin(future::pending())
    };

    let microphone_loop: BoxFuture<_> = if let Switch::Enabled(_config) = settings.audio.microphone
    {
        let microphone_sender = stream_socket.request_stream(AUDIO).await?;
        Box::pin(audio::microphone_loop(
            microphone_sample_rate,
            microphone_sender,
        ))
    } else {
        Box::pin(future::pending())
    };

    let keepalive_sender_loop = {
        let control_sender = Arc::clone(&control_sender);
        //let java_vm = Arc::clone(&java_vm);
        //let activity_ref = Arc::clone(&activity_ref);
        async move {
            let keep_alive_msg =
                ControlBuffer::<ClientControlPacket>::encoded(&ClientControlPacket::KeepAlive)?;
            loop {
                let res = control_sender
                    .lock()
                    .await
                    .send_buffer(&keep_alive_msg)
                    .await;
                if let Err(e) = res {
                    info!("Server disconnected. Cause: {}", e);
                    println!("Server disconnected. Cause: {}", e);
                    // set_loading_message(
                    //     &*java_vm,
                    //     &*activity_ref,
                    //     hostname,
                    //     SERVER_DISCONNECTED_MESSAGE,
                    // )?;
                    break Ok(());
                }

                time::sleep(NETWORK_KEEPALIVE_INTERVAL).await;
            }
        }
    };

    let idr_request_send_loop = async move {
        let request_idr_msg =
            ControlBuffer::<ClientControlPacket>::encoded(&ClientControlPacket::RequestIdr)?;
        let mut last_sent = None;
        loop {
            next_idr_request(last_sent).await;
            println!("Sending IDR Request!");
            control_sender
                .lock()
                .await
                .send_buffer(&request_idr_msg)
                .await?;
            last_sent = Some(Instant::now());
        }
    };

    // let java_vm = Arc::clone(&java_vm);
    // let activity_ref = Arc::clone(&activity_ref);
    let heard_socket = Arc::clone(&stream_socket);
    let control_loop = async move {
        loop {
            // The server sends a keepalive every second.
            match control_receiver
                .recv_while_heard(CONTROL_SILENCE_TIMEOUT, || heard_socket.received_packets())
                .await
            {
                Ok(ServerControlPacket::Restarting) => {
                    info!("Server restarting");
                    println!("Server restarting");
                    // set_loading_message(
                    //     &*java_vm,
                    //     &*activity_ref,
                    //     hostname,
                    //     SERVER_RESTART_MESSAGE
                    // )?;
                    break Ok(());
                }
                Ok(ServerControlPacket::TimeSync(data)) => {
                    let time_sync = TimeSync {
                        type_: 7, // ALVR_PACKET_TYPE_TIME_SYNC
                        mode: data.mode,
                        serverTime: data.server_time,
                        clientTime: data.client_time,
                        sequence: 0,
                        packetsLostTotal: data.packets_lost_total,
                        packetsLostInSecond: data.packets_lost_in_second,
                        averageTotalLatency: 0,
                        averageSendLatency: data.average_send_latency,
                        averageTransportLatency: data.average_transport_latency,
                        averageDecodeLatency: data.average_decode_latency,
                        idleTime: data.idle_time,
                        fecFailure: data.fec_failure,
                        fecFailureInSecond: data.fec_failure_in_second,
                        fecFailureTotal: data.fec_failure_total,
                        fps: data.fps,
                        serverTotalLatency: data.server_total_latency,
                        trackingRecvFrameIndex: data.tracking_recv_frame_index,
                    };

                    unsafe {
                        crate::alxr_on_time_sync(&time_sync);
                    }
                }
                Ok(_) => (),
                Err(e) => {
                    info!("Server disconnected. Cause: {}", e);
                    println!("Server disconnected. Cause: {}", e);
                    // set_loading_message(
                    //     &*java_vm,
                    //     &*activity_ref,
                    //     hostname,
                    //     SERVER_DISCONNECTED_MESSAGE
                    // )?;
                    break Ok(());
                }
            }
        }
    };

    let receive_loop = async move { stream_socket.receive_loop().await };

    // Waited for below: the engine restarts its decoder, unguarded, for the next stream.
    let mut video_task = tokio::spawn(video_receive_loop);

    // Run many tasks concurrently. Threading is managed by the runtime, for best performance.
    let res = tokio::select! {
        res = spawn_cancelable(receive_loop) => {
            if let Err(e) = res {
                info!("Server disconnected. Cause: {}", e);
                println!("Server disconnected. Cause: {}", e);
            }
            // set_loading_message(
            //     &*java_vm,
            //     &*activity_ref,
            //     hostname,
            //     SERVER_DISCONNECTED_MESSAGE
            // )?;
            println!("{0}", SERVER_DISCONNECTED_MESSAGE);
            Ok(())
        },
        res = spawn_cancelable(game_audio_loop) => res,
        res = spawn_cancelable(microphone_loop) => res,
        res = spawn_cancelable(playspace_sync_loop) => res,
        res = spawn_cancelable(input_send_loop) => res,
        res = spawn_cancelable(time_sync_send_loop) => res,
        res = spawn_cancelable(video_error_report_send_loop) => res,
        res = spawn_cancelable(views_config_send_loop) => res,
        res = spawn_cancelable(battery_send_loop) => res,
        res = spawn_cancelable(user_presence_send_loop) => res,
        // Already finished: must not be awaited again.
        res = &mut video_task => return trace_err!(res)?,
        res = spawn_cancelable(haptics_receive_loop) => res,

        // keep these loops on the current task
        res = keepalive_sender_loop => res,
        res = idr_request_send_loop => res,
        res = control_loop => res,
    };

    drop(video_stream_end);
    video_task.await.ok();

    res
}

pub async fn connection_lifecycle_loop(
    headset_info: HeadsetInfoPacket,
    device_name: &str,
    private_identity: PrivateIdentity,
    // java_vm: Arc<JavaVM>,
    // activity_ref: Arc<GlobalRef>,
    // nal_class_ref: Arc<GlobalRef>,
) {
    // set_loading_message(
    //     &*java_vm,
    //     &*activity_ref,
    //     &private_identity.hostname,
    //     INITIAL_MESSAGE,
    // )
    // .ok();
    println!("{0}", INITIAL_MESSAGE);

    loop {
        tokio::join!(
            async {
                let maybe_error = connection_pipeline(
                    &headset_info,
                    device_name.to_owned(),
                    &private_identity,
                    // Arc::clone(&java_vm),
                    // Arc::clone(&activity_ref),
                    // Arc::clone(&nal_class_ref),
                )
                .await;

                if let Err(e) = maybe_error {
                    let message =
                        format!("Connection error:\n{}\nCheck the PC for more details", e);
                    error!("{}", message);
                    println!("{}", message);
                    // set_loading_message(
                    //     &*java_vm,
                    //     &*activity_ref,
                    //     &private_identity.hostname,
                    //     &message,
                    // )
                    // .ok();
                }

                // let any running task or socket shutdown
                time::sleep(CLEANUP_PAUSE).await;
            },
            time::sleep(RETRY_CONNECT_MIN_INTERVAL),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{request_idr, set_waiting_next_idr};

    // How many ms from now the request is sent, None if not within 5 s.
    async fn sent_after(last_sent: Option<Instant>) -> Option<u64> {
        let from = Instant::now();
        time::timeout(Duration::from_secs(5), next_idr_request(last_sent))
            .await
            .ok()
            .map(|_| from.elapsed().as_millis() as u64)
    }

    async fn request_later(after_ms: u64, interval_ms: u32) {
        time::sleep(Duration::from_millis(after_ms)).await;
        request_idr(interval_ms);
    }

    async fn keyframe_later(after_ms: u64) {
        time::sleep(Duration::from_millis(after_ms)).await;
        set_waiting_next_idr(false);
    }

    // One test: the requests are process-wide.
    #[tokio::test(start_paused = true)]
    async fn idr_requests_wait_out_their_interval() {
        // Without a decoder no keyframe is needed: nothing is sent.
        assert_eq!(sent_after(None).await, None);

        // Until the first keyframe has arrived it is asked for every 2 s, sooner if something
        // else asks.
        set_waiting_next_idr(true);
        assert_eq!(sent_after(None).await, Some(0));
        assert_eq!(sent_after(Some(Instant::now())).await, Some(2000));
        let last = Instant::now();
        request_idr(1000);
        assert_eq!(sent_after(Some(last)).await, Some(1000));
        // It arrives during the wait: nothing is sent.
        let last = Instant::now();
        let (sent, _) = tokio::join!(sent_after(Some(last)), keyframe_later(500));
        assert_eq!(sent, None);

        // The first of a connection goes at once, whatever its interval.
        request_idr(1000);
        assert_eq!(sent_after(None).await, Some(0));

        // Nothing asked for: nothing is sent.
        assert_eq!(sent_after(Some(Instant::now())).await, None);

        // After a request was sent, the next one waits out its interval.
        let last = Instant::now();
        request_idr(1000);
        assert_eq!(sent_after(Some(last)).await, Some(1000));

        // One asked for at once cuts the wait short.
        let last = Instant::now();
        request_idr(1000);
        let (sent, _) = tokio::join!(sent_after(Some(last)), request_later(400, 0));
        assert_eq!(sent, Some(400));

        // The shorter of two intervals counts, from the last request sent.
        let last = Instant::now();
        request_idr(1000);
        let (sent, _) = tokio::join!(sent_after(Some(last)), request_later(200, 500));
        assert_eq!(sent, Some(500));
        let last = Instant::now();
        request_idr(1000);
        let (sent, _) = tokio::join!(sent_after(Some(last)), request_later(700, 500));
        assert_eq!(sent, Some(700));

        // A longer interval does not delay a request that is waiting.
        let last = Instant::now();
        request_idr(500);
        let (sent, _) = tokio::join!(sent_after(Some(last)), request_later(200, 1000));
        assert_eq!(sent, Some(500));

        // Both went out as one.
        let last = Instant::now();
        assert_eq!(sent_after(Some(last)).await, None);

        // The interval has long passed: at once.
        request_idr(1000);
        assert_eq!(sent_after(Some(last)).await, Some(0));

        // A keyframe taken during the wait makes another one unnecessary.
        let last = Instant::now();
        request_idr(1000);
        let (sent, _) = tokio::join!(sent_after(Some(last)), keyframe_later(50));
        assert_eq!(sent, None);
        // But not one asked for at once, after dropping packets.
        request_idr(0);
        set_waiting_next_idr(false);
        assert_eq!(sent_after(Some(Instant::now())).await, Some(0));
        // It is older than the frame that asked: then its decoder asks again.
        let last = Instant::now();
        request_idr(1000);
        let older_keyframe = async {
            keyframe_later(50).await;
            request_idr(1000);
        };
        let (sent, _) = tokio::join!(sent_after(Some(last)), older_keyframe);
        assert_eq!(sent, Some(1000));

        // Asked for every 10 ms for 2.5 s, as by a decoder refusing each frame: one a second.
        let mut last = Instant::now();
        let frames = async {
            for _ in 0..250 {
                time::sleep(Duration::from_millis(10)).await;
                request_idr(1000);
            }
        };
        let sends = async {
            let mut sent = Vec::new();
            while let Some(ms) = sent_after(Some(last)).await {
                last = Instant::now();
                sent.push(ms);
            }
            sent
        };
        let (sent, _) = tokio::join!(sends, frames);
        assert_eq!(sent, [1000, 1000, 1000]);
    }
}
