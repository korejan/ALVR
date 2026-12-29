use crate::{
    CLIENTS_UPDATED_NOTIFIER, ClientListAction, EyeFov, HAPTICS_SENDER, RESTART_NOTIFIER,
    SESSION_MANAGER, TIME_SYNC_SENDER, TimeSync, TrackingInfo, TrackingInfo_Controller,
    TrackingPosef, TrackingQuat, TrackingVector2, TrackingVector3, VIDEO_BUFFER_POOL_SIZE,
    VIDEO_SENDER, VideoSender, connection_utils,
};
use alvr_audio::{AudioDevice, AudioDeviceType};
use alvr_common::{
    HEAD_ID, LEFT_HAND_ID, RIGHT_HAND_ID,
    glam::{Mat4, Quat, Vec2, Vec3},
    log,
    prelude::*,
    semver::Version,
};
use alvr_session::{
    CodecType, FrameSize, OpenvrConfig, OpenvrPropValue, OpenvrPropertyKey, ServerEvent, Settings,
    SocketProtocolDefaultVariant,
};
use alvr_sockets::{
    AUDIO, CONTROL_SILENCE_TIMEOUT, ClientConfigPacket, ClientControlPacket, ControlBuffer,
    ControlBufferMut, ControlSocketReceiver, ControlSocketSender, HANDSHAKE_STEP_TIMEOUT, HAPTICS,
    Haptics, HeadsetInfoPacket, INPUT, Input, PeerType, ProtoControlSocket, QuatF16, SenderBuffer,
    ServerControlPacket, StreamReceiver, StreamSocketBuilder, VIDEO, Vec3F16,
    VideoFrameHeaderPacket, spawn_cancelable,
};
use bytemuck::cast_slice_mut;
use futures::future::{BoxFuture, Either};
use settings_schema::Switch;
use std::{
    future,
    net::IpAddr,
    ops::RangeInclusive,
    process::Command,
    str::FromStr,
    sync::{Arc, mpsc as smpsc},
    thread,
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc as tmpsc},
    time,
};

const CONTROL_CONNECT_RETRY_PAUSE: Duration = Duration::from_millis(500);
const RETRY_CONNECT_MIN_INTERVAL: Duration = Duration::from_secs(1);
const NETWORK_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
const CLEANUP_PAUSE: Duration = Duration::from_millis(500);
// A discovered client is already listening; unreachable this long means it left or moved.
const DISCOVERED_CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
// Direct3D 11 has no larger textures.
const TEXTURE_SIZES: RangeInclusive<u32> = 1..=16384;
const REFRESH_RATES: RangeInclusive<f32> = 1.0..=1000.0;
const MICROPHONE_RATES: RangeInclusive<u32> = 8000..=384_000;

fn align32(value: f32) -> u32 {
    ((value / 32.).ceil() * 32.) as u32
}

fn check_eye_sizes((video_w, video_h): (u32, u32), (target_w, target_h): (u32, u32)) -> StrResult {
    let textures = [
        ("video of both eyes", video_w.saturating_mul(2), video_h),
        ("game's picture for each eye", target_w, target_h),
    ];
    for (name, width, height) in textures {
        if !TEXTURE_SIZES.contains(&width) || !TEXTURE_SIZES.contains(&height) {
            return fmt_e!(
                "Change the video resolution: the {name} would be {width}x{height}, but has to be \
                between 1x1 and {max}x{max}",
                max = TEXTURE_SIZES.end()
            );
        }
    }
    Ok(())
}

// The driver divides by the rate: a saved 0 would crash SteamVR at every start.
fn choose_refresh_rate(offered: &[f32], preferred: f32) -> f32 {
    let closest = offered
        .iter()
        .copied()
        .filter(|rate| REFRESH_RATES.contains(rate))
        .min_by(|a, b| (a - preferred).abs().total_cmp(&(b - preferred).abs()));

    let Some(rate) = closest else {
        let rate = preferred.clamp(*REFRESH_RATES.start(), *REFRESH_RATES.end());
        warn!("The client offers no usable refresh rate. Using {rate}Hz");
        return rate;
    };
    if rate != preferred {
        warn!("Chosen refresh rate not supported. Using {rate}Hz");
    }
    rate
}

// The client tells 0 if it does not know its rate.
fn choose_microphone_rate(told: u32, configured: u32) -> u32 {
    if MICROPHONE_RATES.contains(&told) {
        return told;
    }
    let rate = configured.clamp(*MICROPHONE_RATES.start(), *MICROPHONE_RATES.end());
    if told != 0 {
        warn!("The client's microphone rate of {told}Hz is not usable. Using {rate}Hz");
    }
    rate
}

fn mbits_to_bytes(value: u64) -> u32 {
    (value * 1024 * 1024 / 8) as u32
}

#[derive(Clone)]
struct ClientId {
    hostname: String,
    ip: IpAddr,
}

async fn client_discovery(auto_trust_clients: bool) -> StrResult<ClientId> {
    let (ip, handshake_packet) =
        connection_utils::search_client_loop(|handshake_packet| async move {
            crate::update_client_list(
                handshake_packet.hostname.clone(),
                ClientListAction::AddIfMissing {
                    display_name: handshake_packet.device_name,
                },
            );

            if let Some(connection_desc) = SESSION_MANAGER
                .lock()
                .get()
                .client_connections
                .get(&handshake_packet.hostname)
            {
                connection_desc.trusted || auto_trust_clients
            } else {
                false
            }
        })
        .await?;

    Ok(ClientId {
        hostname: handshake_packet.hostname,
        ip,
    })
}

struct ConnectionInfo {
    settings: Settings,
    client_ip: IpAddr,
    client_on_same_host: bool,
    game_audio_sample_rate: u32,
    client_microphone_sample_rate: u32,
    control_sender: ControlSocketSender<ServerControlPacket>,
    control_receiver: ControlSocketReceiver<ClientControlPacket>,
}

async fn client_handshake(
    trusted_discovered_client_id: Option<ClientId>,
) -> StrResult<ConnectionInfo> {
    let (client_ips, connect_timeout) = if let Some(id) = trusted_discovered_client_id {
        (vec![id.ip], DISCOVERED_CLIENT_CONNECT_TIMEOUT)
    } else {
        let manual_ips = SESSION_MANAGER
            .lock()
            .get()
            .client_connections
            .values()
            .flat_map(|client| client.manual_ips.iter().copied())
            .collect();
        // Manually added clients are searched for as long as they stay in the list.
        (manual_ips, Duration::MAX)
    };

    let search_for_client = async {
        loop {
            if let Ok(pair) =
                ProtoControlSocket::connect_to(PeerType::AnyClient(client_ips.clone())).await
            {
                break pair;
            }

            debug!("Timeout while searching for client. Retrying");
            time::sleep(CONTROL_CONNECT_RETRY_PAUSE).await;
        }
    };
    let Ok((mut proto_socket, client_ip)) = time::timeout(connect_timeout, search_for_client).await
    else {
        return fmt_e!("The discovered client cannot be reached anymore");
    };

    let (headset_info, server_ip) = proto_socket
        .recv_timeout::<(HeadsetInfoPacket, IpAddr)>(HANDSHAKE_STEP_TIMEOUT)
        .await
        .map_err(|e| format!("Error while waiting for the headset info: {e}"))?;

    // One copy for the whole connection, as the settings can change meanwhile.
    let mut session = SESSION_MANAGER.lock().get().clone();

    // Without FEC a frame is a single datagram, and most keyframes are too large for one.
    let connection = &mut session.session_settings.connection;
    if !connection.enable_fec
        && !matches!(
            connection.stream_protocol.variant,
            SocketProtocolDefaultVariant::Tcp
        )
    {
        connection.enable_fec = true;
        warn!(
            "Using FEC although it is turned off: over UDP most keyframes are too large without \
            it. Use the TCP protocol to stream without FEC."
        );
    }

    let settings = session.to_settings();

    let (eye_width, eye_height) = match settings.video.render_resolution {
        FrameSize::Scale(scale) => (
            headset_info.recommended_eye_width as f32 * scale,
            headset_info.recommended_eye_height as f32 * scale,
        ),
        FrameSize::Absolute { width, height } => (width as f32 / 2_f32, height as f32),
    };
    let video_eye_width = align32(eye_width);
    let video_eye_height = align32(eye_height);

    let (eye_width, eye_height) = match settings.video.recommended_target_resolution {
        FrameSize::Scale(scale) => (
            headset_info.recommended_eye_width as f32 * scale,
            headset_info.recommended_eye_height as f32 * scale,
        ),
        FrameSize::Absolute { width, height } => (width as f32 / 2_f32, height as f32),
    };
    let target_eye_width = align32(eye_width);
    let target_eye_height = align32(eye_height);

    check_eye_sizes(
        (video_eye_width, video_eye_height),
        (target_eye_width, target_eye_height),
    )?;

    let fps = choose_refresh_rate(
        &headset_info.available_refresh_rates,
        settings.video.preferred_fps,
    );

    let dashboard_url = format!(
        "http://{server_ip}:{}/",
        settings.connection.web_server_port
    );

    let game_audio_sample_rate = if let Switch::Enabled(game_audio_desc) = settings.audio.game_audio
    {
        let game_audio_device = AudioDevice::new(
            settings.audio.linux_backend,
            game_audio_desc.device_id,
            AudioDeviceType::Output,
        )?;

        if let Switch::Enabled(microphone_desc) = settings.audio.microphone {
            let microphone_device = AudioDevice::new(
                settings.audio.linux_backend,
                microphone_desc.input_device_id,
                AudioDeviceType::VirtualMicrophoneInput,
            )?;
            #[cfg(not(target_os = "linux"))]
            if game_audio_device.is_same_device(&microphone_device)? {
                return fmt_e!("Game audio and microphone cannot point to the same device!");
            }
        }

        trace_err!(alvr_audio::get_sample_rate(&game_audio_device))?
    } else {
        0
    };

    let version = Version::from_str(&headset_info.reserved).ok();

    let client_config = ClientConfigPacket {
        session_desc: {
            let mut session = session.clone();
            if cfg!(target_os = "linux") {
                session.session_settings.video.foveated_rendering.enabled = false;
            }

            trace_err!(serde_json::to_string(&session))?
        },
        dashboard_url,
        eye_resolution_width: video_eye_width,
        eye_resolution_height: video_eye_height,
        fps,
        game_audio_sample_rate,
        reserved: "".into(),
        server_version: version,
    };
    proto_socket.send(&client_config).await?;

    let client_on_same_host = proto_socket.is_peer_on_same_host()?;
    let (mut control_sender, control_receiver) = proto_socket.split();

    let session_settings = &session.session_settings;

    let controller_pose_offset = match settings.headset.controllers {
        Switch::Enabled(content) => {
            if content.clientside_prediction {
                0.
            } else {
                content.pose_time_offset
            }
        }
        Switch::Disabled => 0.,
    };

    let nvenc_overrides = settings.video.advanced_codec_options.nvenc_overrides;
    let amf_controls = settings.video.advanced_codec_options.amf_controls;

    let new_openvr_config = OpenvrConfig {
        universe_id: settings.headset.universe_id,
        headset_serial_number: settings.headset.serial_number,
        headset_tracking_system_name: settings.headset.tracking_system_name,
        headset_model_number: settings.headset.model_number,
        headset_driver_version: settings.headset.driver_version,
        headset_manufacturer_name: settings.headset.manufacturer_name,
        headset_render_model_name: settings.headset.render_model_name,
        headset_registered_device_type: settings.headset.registered_device_type,
        eye_resolution_width: video_eye_width,
        eye_resolution_height: video_eye_height,
        target_eye_resolution_width: target_eye_width,
        target_eye_resolution_height: target_eye_height,
        seconds_from_vsync_to_photons: settings.video.seconds_from_vsync_to_photons,
        force_3dof: settings.headset.force_3dof,
        tracking_ref_only: settings.headset.tracking_ref_only,
        enable_vive_tracker_proxy: settings.headset.enable_vive_tracker_proxy,
        aggressive_keyframe_resend: settings.connection.aggressive_keyframe_resend,
        adapter_index: settings.video.adapter_index,
        codec: matches!(settings.video.codec, CodecType::HEVC) as _,
        color_range: settings.video.color_range as u32,
        rate_control_mode: settings.video.rate_control_mode as u32,
        filler_data: settings.video.filler_data,
        entropy_coding: settings.video.entropy_coding as u32,
        refresh_rate: fps as _,
        use_10bit_encoder: settings.video.use_10bit_encoder,
        enable_vbaq: amf_controls.enable_vbaq,
        use_preproc: amf_controls.use_preproc,
        preproc_sigma: amf_controls.preproc_sigma,
        preproc_tor: amf_controls.preproc_tor,
        encoder_quality_preset: settings.video.advanced_codec_options.encoder_quality_preset as u32,
        force_sw_encoding: false, //force_sw_encoding: settings.video.force_sw_encoding,
        sw_thread_count: settings.video.sw_thread_count,
        encode_bitrate_mbs: settings.video.encode_bitrate_mbs,
        enable_adaptive_bitrate: session_settings.video.adaptive_bitrate.enabled,
        bitrate_maximum: session_settings
            .video
            .adaptive_bitrate
            .content
            .bitrate_maximum,
        latency_target: session_settings
            .video
            .adaptive_bitrate
            .content
            .latency_target,
        latency_use_frametime: session_settings
            .video
            .adaptive_bitrate
            .content
            .latency_use_frametime
            .enabled,
        latency_target_maximum: session_settings
            .video
            .adaptive_bitrate
            .content
            .latency_use_frametime
            .content
            .latency_target_maximum,
        latency_target_offset: session_settings
            .video
            .adaptive_bitrate
            .content
            .latency_use_frametime
            .content
            .latency_target_offset,
        latency_threshold: session_settings
            .video
            .adaptive_bitrate
            .content
            .latency_threshold,
        bitrate_up_rate: session_settings
            .video
            .adaptive_bitrate
            .content
            .bitrate_up_rate,
        bitrate_down_rate: session_settings
            .video
            .adaptive_bitrate
            .content
            .bitrate_down_rate,
        bitrate_light_load_threshold: session_settings
            .video
            .adaptive_bitrate
            .content
            .bitrate_light_load_threshold,
        controllers_tracking_system_name: session_settings
            .headset
            .controllers
            .content
            .tracking_system_name
            .clone(),
        controllers_manufacturer_name: session_settings
            .headset
            .controllers
            .content
            .manufacturer_name
            .clone(),
        controllers_model_number: session_settings
            .headset
            .controllers
            .content
            .model_number
            .clone(),
        render_model_name_left_controller: session_settings
            .headset
            .controllers
            .content
            .render_model_name_left
            .clone(),
        render_model_name_right_controller: session_settings
            .headset
            .controllers
            .content
            .render_model_name_right
            .clone(),
        controllers_serial_number: session_settings
            .headset
            .controllers
            .content
            .serial_number
            .clone(),
        controllers_type_left: session_settings
            .headset
            .controllers
            .content
            .ctrl_type_left
            .clone(),
        controllers_type_right: session_settings
            .headset
            .controllers
            .content
            .ctrl_type_right
            .clone(),
        controllers_registered_device_type: session_settings
            .headset
            .controllers
            .content
            .registered_device_type
            .clone(),
        controllers_input_profile_path: session_settings
            .headset
            .controllers
            .content
            .input_profile_path
            .clone(),
        controllers_mode_idx: session_settings.headset.controllers.content.mode_idx,
        controllers_enabled: session_settings.headset.controllers.enabled,
        position_offset: settings.headset.position_offset,
        tracking_frame_offset: settings.headset.tracking_frame_offset,
        controller_pose_offset,
        serverside_prediction: session_settings
            .headset
            .controllers
            .content
            .serverside_prediction,
        linear_velocity_cutoff: session_settings
            .headset
            .controllers
            .content
            .linear_velocity_cutoff,
        angular_velocity_cutoff: session_settings
            .headset
            .controllers
            .content
            .angular_velocity_cutoff,
        position_offset_left: session_settings
            .headset
            .controllers
            .content
            .position_offset_left,
        rotation_offset_left: session_settings
            .headset
            .controllers
            .content
            .rotation_offset_left,
        haptics_intensity: session_settings
            .headset
            .controllers
            .content
            .haptics_intensity,
        haptics_amplitude_curve: session_settings
            .headset
            .controllers
            .content
            .haptics_amplitude_curve,
        haptics_min_duration: session_settings
            .headset
            .controllers
            .content
            .haptics_min_duration,
        haptics_low_duration_amplitude_multiplier: session_settings
            .headset
            .controllers
            .content
            .haptics_low_duration_amplitude_multiplier,
        haptics_low_duration_range: session_settings
            .headset
            .controllers
            .content
            .haptics_low_duration_range,
        use_headset_tracking_system: session_settings
            .headset
            .controllers
            .content
            .use_headset_tracking_system,
        enable_foveated_rendering: session_settings.video.foveated_rendering.enabled,
        foveation_center_size_x: session_settings
            .video
            .foveated_rendering
            .content
            .center_size_x,
        foveation_center_size_y: session_settings
            .video
            .foveated_rendering
            .content
            .center_size_y,
        foveation_center_shift_x: session_settings
            .video
            .foveated_rendering
            .content
            .center_shift_x,
        foveation_center_shift_y: session_settings
            .video
            .foveated_rendering
            .content
            .center_shift_y,
        foveation_edge_ratio_x: session_settings
            .video
            .foveated_rendering
            .content
            .edge_ratio_x,
        foveation_edge_ratio_y: session_settings
            .video
            .foveated_rendering
            .content
            .edge_ratio_y,
        enable_color_correction: session_settings.video.color_correction.enabled,
        brightness: session_settings.video.color_correction.content.brightness,
        contrast: session_settings.video.color_correction.content.contrast,
        saturation: session_settings.video.color_correction.content.saturation,
        gamma: session_settings.video.color_correction.content.gamma,
        sharpening: session_settings.video.color_correction.content.sharpening,
        enable_fec: session_settings.connection.enable_fec,
        linux_async_reprojection: session_settings.extra.patches.linux_async_reprojection,
        nvenc_tuning_preset: nvenc_overrides.tuning_preset as u32,
        nvenc_multi_pass: nvenc_overrides.multi_pass as u32,
        nvenc_adaptive_quantization_mode: nvenc_overrides.adaptive_quantization_mode as u32,
        nvenc_low_delay_key_frame_scale: nvenc_overrides.low_delay_key_frame_scale,
        nvenc_refresh_rate: nvenc_overrides.refresh_rate,
        enable_intra_refresh: nvenc_overrides.enable_intra_refresh,
        intra_refresh_period: nvenc_overrides.intra_refresh_period,
        intra_refresh_count: nvenc_overrides.intra_refresh_count,
        max_num_ref_frames: nvenc_overrides.max_num_ref_frames,
        gop_length: nvenc_overrides.gop_length,
        p_frame_strategy: nvenc_overrides.p_frame_strategy,
        nvenc_rate_control_mode: nvenc_overrides.rate_control_mode,
        rc_buffer_size: nvenc_overrides.rc_buffer_size,
        rc_initial_delay: nvenc_overrides.rc_initial_delay,
        rc_max_bitrate: nvenc_overrides.rc_max_bitrate,
        rc_average_bitrate: nvenc_overrides.rc_average_bitrate,
        nvenc_enable_weighted_prediction: nvenc_overrides.enable_weighted_prediction,
    };

    if SESSION_MANAGER.lock().get().openvr_config != new_openvr_config {
        SESSION_MANAGER.lock().get_mut().openvr_config = new_openvr_config;

        control_sender
            .send(&ServerControlPacket::Restarting)
            .await
            .ok();

        crate::notify_restart_driver();

        // waiting for execution canceling
        future::pending::<()>().await;
    }

    Ok(ConnectionInfo {
        settings: session.to_settings(),
        client_ip,
        client_on_same_host,
        game_audio_sample_rate,
        client_microphone_sample_rate: headset_info.microphone_sample_rate,
        control_sender,
        control_receiver,
    })
}

// close stream on Drop (manual disconnection or execution canceling)
struct StreamCloseGuard;

impl Drop for StreamCloseGuard {
    fn drop(&mut self) {
        unsafe { crate::DeinitializeStreaming() };

        let settings = SESSION_MANAGER.lock().get().to_settings();

        let on_disconnect_script = settings.connection.on_disconnect_script;
        if !on_disconnect_script.is_empty() {
            info!("Running on disconnect script (disconnect): {on_disconnect_script}");
            if let Err(e) = Command::new(&on_disconnect_script)
                .env("ACTION", "disconnect")
                .spawn()
            {
                warn!("Failed to run disconnect script: {e}");
            }
        }
    }
}

#[cfg(windows)]
fn set_audio_property(key: OpenvrPropertyKey, device_id: String) {
    unsafe {
        crate::SetOpenvrProperty(
            *HEAD_ID,
            crate::to_cpp_openvr_prop(key, OpenvrPropValue::String(device_id)),
        );
    }
}

// Guard to restore OpenVR audio device property on drop
#[cfg(windows)]
struct OpenvrAudioPropertyGuard {
    property_key: OpenvrPropertyKey,
    original_device_id: String,
}

#[cfg(windows)]
impl Drop for OpenvrAudioPropertyGuard {
    fn drop(&mut self) {
        set_audio_property(
            self.property_key.clone(),
            std::mem::take(&mut self.original_device_id),
        );
    }
}

// Tells SteamVR to record from `microphone_device`, the other end of `input_device`'s virtual
// cable. The cable must not also carry the game audio, or the client hears its microphone.
#[cfg(windows)]
fn set_recording_device(
    microphone_device: &AudioDevice,
    input_device: &AudioDevice,
    game_audio_device: Option<&AudioDevice>,
) -> StrResult {
    if let Some(device) = game_audio_device
        && device.is_same_device(input_device)?
    {
        return fmt_e!("Game audio and microphone cannot point to the same device!");
    }

    set_audio_property(
        OpenvrPropertyKey::AudioDefaultRecordingDeviceId,
        alvr_audio::get_windows_device_id(microphone_device)?,
    );

    Ok(())
}

async fn connection_pipeline() -> StrResult {
    let mut trusted_discovered_client_id = None;
    let connection_info = loop {
        let client_discovery_config = SESSION_MANAGER
            .lock()
            .get()
            .to_settings()
            .connection
            .client_discovery;

        let try_connection_future: BoxFuture<Either<StrResult<ClientId>, _>> =
            if let (Switch::Enabled(config), None) =
                (client_discovery_config, &trusted_discovered_client_id)
            {
                Box::pin(async move {
                    let either = futures::future::select(
                        Box::pin(client_discovery(config.auto_trust_clients)),
                        Box::pin(client_handshake(None)),
                    )
                    .await;

                    match either {
                        Either::Left((res, _)) => Either::Left(res),
                        Either::Right((res, _)) => Either::Right(res),
                    }
                })
            } else {
                Box::pin(async {
                    Either::Right(client_handshake(trusted_discovered_client_id.clone()).await)
                })
            };

        tokio::select! {
            res = try_connection_future => {
                match res {
                    Either::Left(Ok(client_ip)) => {
                        trusted_discovered_client_id = Some(client_ip);
                    }
                    Either::Left(Err(e)) => {
                        error!("Client discovery failed: {e}");
                        return Ok(())
                    }
                    Either::Right(Ok(connection_info)) => {
                        break connection_info;
                    }
                    Either::Right(Err(e)) => {
                        // do not treat handshake problems as an hard error
                        warn!("Handshake: {e}");
                        return Ok(());
                    }
                }
            }
            _ = CLIENTS_UPDATED_NOTIFIER.notified() => return Ok(()),
        };

        time::sleep(CLEANUP_PAUSE).await;
    };

    let ConnectionInfo {
        settings,
        client_ip,
        client_on_same_host,
        game_audio_sample_rate,
        client_microphone_sample_rate,
        control_sender,
        mut control_receiver,
    } = connection_info;
    let control_sender = Arc::new(Mutex::new(control_sender));

    control_sender
        .lock()
        .await
        .send(&ServerControlPacket::StartStream)
        .await?;

    match control_receiver.recv_timeout(HANDSHAKE_STEP_TIMEOUT).await {
        Ok(ClientControlPacket::StreamReady) => {}
        Ok(_) => {
            return fmt_e!("Got unexpected packet waiting for stream ack");
        }
        Err(e) => {
            return fmt_e!("Error while waiting for stream ack: {e}");
        }
    }

    let stream_socket = tokio::select! {
        res = StreamSocketBuilder::connect_to_client(
            client_ip,
            alvr_sockets::client_stream_port(settings.connection.stream_port, client_on_same_host),
            settings.connection.stream_port,
            settings.connection.stream_protocol,
            mbits_to_bytes(settings.video.encode_bitrate_mbs),
            settings.connection.server_send_buffer_bytes,
            settings.connection.server_recv_buffer_bytes,
        ) => res?,
        _ = time::sleep(Duration::from_secs(5)) => {
            return fmt_e!("Timeout while setting up streams");
        }
    };
    let stream_socket = Arc::new(stream_socket);

    alvr_session::log_event(ServerEvent::ClientConnected);

    {
        let on_connect_script = settings.connection.on_connect_script;

        if !on_connect_script.is_empty() {
            info!("Running on connect script (connect): {on_connect_script}");
            if let Err(e) = Command::new(&on_connect_script)
                .env("ACTION", "connect")
                .spawn()
            {
                warn!("Failed to run connect script: {e}");
            }
        }
    }

    unsafe { crate::InitializeStreaming() };
    let _stream_guard = StreamCloseGuard;

    #[cfg(windows)]
    let mut game_audio_device = None;

    let game_audio_loop: BoxFuture<_> = if let Switch::Enabled(desc) = settings.audio.game_audio {
        let device = AudioDevice::new(
            settings.audio.linux_backend,
            desc.device_id,
            AudioDeviceType::Output,
        )?;
        let mut sender = stream_socket.request_stream(AUDIO).await?;
        let mute_when_streaming = desc.mute_when_streaming;

        #[cfg(windows)]
        let linux_backend = settings.audio.linux_backend;
        #[cfg(windows)]
        {
            game_audio_device = Some(device.clone());
        }

        Box::pin(async move {
            #[cfg(windows)]
            let _audio_prop_guard = {
                // Get original default device ID to restore on drop
                let default_device = AudioDevice::new(
                    linux_backend,
                    alvr_session::AudioDeviceId::Default,
                    AudioDeviceType::Output,
                )?;
                let original_device_id = alvr_audio::get_windows_device_id(&default_device)?;

                // Set the new device
                let device_id = alvr_audio::get_windows_device_id(&device)?;
                set_audio_property(OpenvrPropertyKey::AudioDefaultPlaybackDeviceId, device_id);

                OpenvrAudioPropertyGuard {
                    property_key: OpenvrPropertyKey::AudioDefaultPlaybackDeviceId,
                    original_device_id,
                }
            };

            // PipeWire comes back, for example after a restart, and with the same sample rate. The
            // stream goes on without sound until then.
            #[cfg(target_os = "linux")]
            if matches!(device, AudioDevice::PipeWire(_)) {
                let mut last_failure = String::new();
                info!(
                    "Capturing audio device \"{}\" with PipeWire",
                    device.name()?
                );
                loop {
                    let start = time::Instant::now();
                    let recording = alvr_audio::record_audio_loop(
                        device.clone(),
                        2,
                        game_audio_sample_rate,
                        mute_when_streaming,
                        &mut sender,
                    );
                    if let Err(e) = recording.await {
                        alvr_audio::log_failure(
                            "Game audio",
                            start.elapsed(),
                            e,
                            &mut last_failure,
                        );
                    }
                    time::sleep_until(start + alvr_audio::DEVICE_RETRY_INTERVAL).await;
                }
            }

            // Fails if the default device's sample rate changed: the next connection tells it.
            alvr_audio::record_audio_loop(
                device,
                2,
                game_audio_sample_rate,
                mute_when_streaming,
                &mut sender,
            )
            .await
        })
    } else {
        Box::pin(future::pending())
    };

    let microphone_loop: BoxFuture<_> = if let Switch::Enabled(desc) = settings.audio.microphone {
        let input_device = AudioDevice::new(
            settings.audio.linux_backend,
            desc.input_device_id.clone(),
            AudioDeviceType::VirtualMicrophoneInput,
        )?;
        let mut receiver = stream_socket.subscribe_to_stream(AUDIO).await?;

        let linux_backend = settings.audio.linux_backend;
        let input_device_id = desc.input_device_id;

        let sample_rate = choose_microphone_rate(client_microphone_sample_rate, desc.sample_rate);
        let config = desc.config;

        Box::pin(async move {
            #[cfg(windows)]
            let microphone_device = AudioDevice::new(
                linux_backend,
                desc.output_device_id.clone(),
                AudioDeviceType::VirtualMicrophoneOutput {
                    matching_input_device_name: input_device.name()?,
                },
            )?;

            #[cfg(windows)]
            let _audio_prop_guard = {
                // Get original default recording device ID to restore on drop
                let default_device = AudioDevice::new(
                    linux_backend,
                    alvr_session::AudioDeviceId::Default,
                    AudioDeviceType::Input,
                )?;
                let original_device_id = alvr_audio::get_windows_device_id(&default_device)?;

                // Set the new device
                set_recording_device(
                    &microphone_device,
                    &input_device,
                    game_audio_device.as_ref(),
                )?;

                OpenvrAudioPropertyGuard {
                    property_key: OpenvrPropertyKey::AudioDefaultRecordingDeviceId,
                    original_device_id,
                }
            };

            let mut is_first_try = true;
            let play = async move |receiver: &mut StreamReceiver<()>| {
                let device = if std::mem::take(&mut is_first_try) {
                    input_device.clone()
                } else {
                    let device = input_device.find_again(
                        linux_backend,
                        input_device_id.clone(),
                        AudioDeviceType::VirtualMicrophoneInput,
                    )?;
                    #[cfg(windows)]
                    set_recording_device(
                        &microphone_device.find_again(
                            linux_backend,
                            desc.output_device_id.clone(),
                            AudioDeviceType::VirtualMicrophoneOutput {
                                matching_input_device_name: device.name()?,
                            },
                        )?,
                        &device,
                        game_audio_device.as_ref(),
                    )?;
                    device
                };
                alvr_audio::play_audio_loop(device, 1, sample_rate, config, receiver).await
            };
            alvr_audio::play_with_retries("Microphone playback", &mut receiver, play).await
        })
    } else {
        Box::pin(future::pending())
    };

    let video_send_loop = {
        let mut socket_sender = stream_socket.request_stream(VIDEO).await?;
        async move {
            let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();

            let (recycle_sender, recycle_receiver) = tmpsc::channel(VIDEO_BUFFER_POOL_SIZE);
            for _ in 0..VIDEO_BUFFER_POOL_SIZE {
                recycle_sender
                    .send(SenderBuffer::<VideoFrameHeaderPacket>::new(VIDEO, 0).unwrap())
                    .await
                    .ok();
            }

            *VIDEO_SENDER.lock() = Some(VideoSender {
                sender: data_sender,
                recycle_receiver,
            });

            // Video reaches the client only from here on, so request its first keyframe now.
            unsafe { crate::RequestIDR() };

            while let Some(mut buffer) = data_receiver.recv().await {
                socket_sender.send_buffer_ref(&mut buffer).await.ok();
                recycle_sender.send(buffer).await.ok(); // Recycle buffer back to pool
            }

            *VIDEO_SENDER.lock() = None;

            Ok(())
        }
    };

    let time_sync_send_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();
            *TIME_SYNC_SENDER.lock() = Some(data_sender);

            let mut buffer = ControlBufferMut::<ServerControlPacket>::new()?;
            while let Some(time_sync) = data_receiver.recv().await {
                buffer.encode(&ServerControlPacket::TimeSync(time_sync))?;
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

    let haptics_send_loop = {
        let mut socket_sender = stream_socket.request_stream(HAPTICS).await?;
        async move {
            let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();
            *HAPTICS_SENDER.lock() = Some(data_sender);

            let mut buffer = SenderBuffer::<Haptics>::new(HAPTICS, 0)?;
            while let Some(haptics) = data_receiver.recv().await {
                buffer.encode(&haptics)?;
                socket_sender.send_buffer_ref(&mut buffer).await.ok();
            }

            Ok(())
        }
    };

    #[inline(always)]
    fn to_tracking_quat(quat: &Quat) -> TrackingQuat {
        TrackingQuat {
            x: quat.x,
            y: quat.y,
            z: quat.z,
            w: quat.w,
        }
    }

    #[inline(always)]
    fn to_tracking_vector2(vec: &Vec2) -> TrackingVector2 {
        TrackingVector2 { x: vec.x, y: vec.y }
    }

    #[inline(always)]
    fn to_tracking_vector3(vec: &Vec3) -> TrackingVector3 {
        TrackingVector3 {
            x: vec.x,
            y: vec.y,
            z: vec.z,
        }
    }

    #[inline(always)]
    fn convert_to_quat_f32<const N: usize>(src: &[QuatF16; N]) -> [TrackingQuat; N] {
        const {
            assert!(
                std::mem::size_of::<TrackingQuat>() % std::mem::size_of::<f32>() == 0,
                "size of TrackingQuat must be divisible by size of f32"
            );
        }
        let mut array: std::mem::MaybeUninit<[TrackingQuat; N]> = std::mem::MaybeUninit::uninit();
        let dst = unsafe { &mut *array.as_mut_ptr() };
        let dst_f32: &mut [f32] = cast_slice_mut(dst);
        QuatF16::convert_to_f32_slice(src, dst_f32);
        unsafe { array.assume_init() }
    }

    #[inline(always)]
    fn convert_to_vec3_f32<const N: usize>(src: &[Vec3F16; N]) -> [TrackingVector3; N] {
        const {
            assert!(
                std::mem::size_of::<TrackingVector3>() % std::mem::size_of::<f32>() == 0,
                "size of TrackingVector3 must be divisible by size of f32"
            );
        }
        let mut array: std::mem::MaybeUninit<[TrackingVector3; N]> =
            std::mem::MaybeUninit::uninit();
        let dst = unsafe { &mut *array.as_mut_ptr() };
        let dst_f32: &mut [f32] = cast_slice_mut(dst);
        Vec3F16::convert_to_f32_slice(src, dst_f32);
        unsafe { array.assume_init() }
    }

    let input_receive_loop = {
        let mut receiver = stream_socket.subscribe_to_stream::<Input>(INPUT).await?;
        async move {
            loop {
                let packet = receiver.recv().await?;
                // Tracking older than what was already applied would move devices back in time.
                if packet.is_late {
                    continue;
                }
                let input = packet.header;

                let find_motion = |device_id: u64| {
                    input
                        .device_motions
                        .iter()
                        .find(|(_, id)| *id == device_id)
                        .map(|(motion, _)| motion)
                };
                let (Some(head_motion), Some(left_hand_motion), Some(right_hand_motion)) = (
                    find_motion(*HEAD_ID),
                    find_motion(*LEFT_HAND_ID),
                    find_motion(*RIGHT_HAND_ID),
                ) else {
                    continue;
                };

                let tracking_info = TrackingInfo {
                    targetTimestampNs: input.target_timestamp.as_nanos() as _,
                    headPose: TrackingPosef {
                        orientation: to_tracking_quat(&head_motion.orientation),
                        position: to_tracking_vector3(&head_motion.position),
                    },
                    mounted: input.legacy.mounted,
                    controller: [
                        TrackingInfo_Controller {
                            enabled: input.legacy.controllers[0].enabled,
                            isHand: input.legacy.controllers[0].is_hand,
                            buttons: input.legacy.controllers[0].buttons,
                            joystickPosition: to_tracking_vector2(
                                &input.legacy.controllers[0].joystick_position,
                            ),
                            trackpadPosition: to_tracking_vector2(
                                &input.legacy.controllers[0].trackpad_position,
                            ),
                            triggerValue: input.legacy.controllers[0].trigger_value,
                            gripValue: input.legacy.controllers[0].grip_value,
                            pose: TrackingPosef {
                                orientation: to_tracking_quat(&left_hand_motion.orientation),
                                position: to_tracking_vector3(&left_hand_motion.position),
                            },
                            angularVelocity: to_tracking_vector3(
                                &left_hand_motion.angular_velocity.unwrap_or(Vec3::ZERO),
                            ),
                            linearVelocity: to_tracking_vector3(
                                &left_hand_motion.linear_velocity.unwrap_or(Vec3::ZERO),
                            ),
                            boneRotations: convert_to_quat_f32(
                                &input.legacy.controllers[0].bone_rotations,
                            ),
                            bonePositionsBase: convert_to_vec3_f32(
                                &input.legacy.controllers[0].bone_positions_base,
                            ),
                            boneRootPose: TrackingPosef {
                                orientation: to_tracking_quat(&left_hand_motion.orientation),
                                position: to_tracking_vector3(&left_hand_motion.position),
                            },
                            handFingerConfidences: input.legacy.controllers[0]
                                .hand_finger_confience,
                        },
                        TrackingInfo_Controller {
                            enabled: input.legacy.controllers[1].enabled,
                            isHand: input.legacy.controllers[1].is_hand,
                            buttons: input.legacy.controllers[1].buttons,
                            joystickPosition: to_tracking_vector2(
                                &input.legacy.controllers[1].joystick_position,
                            ),
                            trackpadPosition: to_tracking_vector2(
                                &input.legacy.controllers[1].trackpad_position,
                            ),
                            triggerValue: input.legacy.controllers[1].trigger_value,
                            gripValue: input.legacy.controllers[1].grip_value,
                            pose: TrackingPosef {
                                orientation: to_tracking_quat(&right_hand_motion.orientation),
                                position: to_tracking_vector3(&right_hand_motion.position),
                            },
                            angularVelocity: to_tracking_vector3(
                                &right_hand_motion.angular_velocity.unwrap_or(Vec3::ZERO),
                            ),
                            linearVelocity: to_tracking_vector3(
                                &right_hand_motion.linear_velocity.unwrap_or(Vec3::ZERO),
                            ),
                            boneRotations: convert_to_quat_f32(
                                &input.legacy.controllers[1].bone_rotations,
                            ),
                            bonePositionsBase: convert_to_vec3_f32(
                                &input.legacy.controllers[1].bone_positions_base,
                            ),
                            boneRootPose: TrackingPosef {
                                orientation: to_tracking_quat(&right_hand_motion.orientation),
                                position: to_tracking_vector3(&right_hand_motion.position),
                            },
                            handFingerConfidences: input.legacy.controllers[1]
                                .hand_finger_confience,
                        },
                    ],
                };

                unsafe { crate::InputReceive(&tracking_info) };
            }
        }
    };

    let (playspace_sync_sender, playspace_sync_receiver) = smpsc::channel::<Vec2>();

    let is_tracking_ref_only = settings.headset.tracking_ref_only;
    if !is_tracking_ref_only {
        // use a separate thread because SetChaperone() is blocking
        thread::spawn(move || {
            while let Ok(packet) = playspace_sync_receiver.recv() {
                let width = f32::max(packet.x, 2.0);
                let height = f32::max(packet.y, 2.0);
                unsafe { crate::SetChaperone(width, height) };
            }
        });
    }

    let keepalive_loop = {
        let control_sender = Arc::clone(&control_sender);
        async move {
            let keep_alive_msg =
                ControlBuffer::<ServerControlPacket>::encoded(&ServerControlPacket::KeepAlive)?;
            loop {
                let res = control_sender
                    .lock()
                    .await
                    .send_buffer(&keep_alive_msg)
                    .await;
                if let Err(e) = res {
                    alvr_session::log_event(ServerEvent::ClientDisconnected);
                    info!("Client disconnected. Cause: {e}");
                    break Ok(());
                }
                time::sleep(NETWORK_KEEPALIVE_INTERVAL).await;
            }
        }
    };

    let heard_socket = Arc::clone(&stream_socket);
    let control_loop = async move {
        loop {
            // Keepalives arrive every second. Timed per recv, so handling time is not silence.
            match control_receiver
                .recv_while_heard(CONTROL_SILENCE_TIMEOUT, || heard_socket.received_packets())
                .await
            {
                Ok(ClientControlPacket::PlayspaceSync(packet)) => {
                    if !is_tracking_ref_only {
                        playspace_sync_sender.send(packet).ok();
                    }
                }
                Ok(ClientControlPacket::RequestIdr) => unsafe { crate::RequestIDR() },
                Ok(ClientControlPacket::TimeSync(data)) => {
                    let time_sync = TimeSync {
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

                    unsafe { crate::TimeSyncReceive(&time_sync) };
                }
                Ok(ClientControlPacket::VideoErrorReport) => unsafe {
                    crate::VideoErrorReportReceive()
                },
                Ok(ClientControlPacket::ViewsConfig(config)) => unsafe {
                    let mut verts = [Vec::new(), Vec::new()];
                    let mut indxs = [Vec::new(), Vec::new()];
                    let empty_ham = crate::HiddenAreaMesh {
                        vertices: std::ptr::null(),
                        vertexCount: 0,
                        indices: std::ptr::null(),
                        indexCount: 0,
                    };
                    let mut hams = [empty_ham, empty_ham];
                    for i in 0..hams.len() {
                        let src_ham = &config.hidden_area_meshes[i];
                        if src_ham.vertices.len() == 0 || src_ham.indices.len() == 0 {
                            break;
                        }
                        indxs[i] = src_ham.indices.clone();
                        verts[i].reserve(src_ham.vertices.len());
                        for v in &src_ham.vertices {
                            verts[i].push(TrackingVector2 { x: v.x, y: v.y });
                        }
                        hams[i] = crate::HiddenAreaMesh {
                            vertices: verts[i].as_ptr(),
                            vertexCount: verts[i].len() as _,
                            indices: indxs[i].as_ptr(),
                            indexCount: indxs[i].len() as _,
                        };
                    }
                    let vc = crate::ViewsConfigData {
                        fov: [
                            EyeFov {
                                left: config.fov[0].left,
                                right: config.fov[0].right,
                                top: config.fov[0].top,
                                bottom: config.fov[0].bottom,
                            },
                            EyeFov {
                                left: config.fov[1].left,
                                right: config.fov[1].right,
                                top: config.fov[1].top,
                                bottom: config.fov[1].bottom,
                            },
                        ],
                        ipd_m: config.ipd_m,
                        hidden_area_mesh: hams,
                    };
                    crate::SetViewsConfig(&vc);
                },
                Ok(ClientControlPacket::Battery(packet)) => unsafe {
                    crate::SetBattery(packet.device_id, packet.gauge_value, packet.is_plugged);
                },
                Ok(ClientControlPacket::UserPresence(is_present)) => unsafe {
                    crate::SetUserPresence(is_present);
                },
                Ok(_) => (),
                Err(e) => {
                    alvr_session::log_event(ServerEvent::ClientDisconnected);
                    info!("Client disconnected. Cause: {e}");
                    break;
                }
            }
        }

        Ok(())
    };

    let receive_loop = async move { stream_socket.receive_loop().await };

    tokio::select! {
        // Spawn new tasks and let the runtime manage threading
        res = spawn_cancelable(receive_loop) => {
            alvr_session::log_event(ServerEvent::ClientDisconnected);
            if let Err(e) = res {
                info!("Client disconnected. Cause: {e}" );
            }

            Ok(())
        },
        res = spawn_cancelable(game_audio_loop) => res,
        res = spawn_cancelable(microphone_loop) => res,
        res = spawn_cancelable(video_send_loop) => res,
        res = spawn_cancelable(time_sync_send_loop) => res,
        res = spawn_cancelable(haptics_send_loop) => res,
        res = spawn_cancelable(input_receive_loop) => res,

        // Leave these loops on the current task
        res = keepalive_loop => res,
        res = control_loop => res,

        _ = RESTART_NOTIFIER.notified() => {
                control_sender
                    .lock()
                    .await
                    .send(&ServerControlPacket::Restarting)
                    .await
                    .ok();

            Ok(())
        }
    }
}

pub async fn connection_lifecycle_loop() {
    loop {
        tokio::join!(
            async {
                alvr_common::show_err(connection_pipeline().await);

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

    #[test]
    fn only_sizes_that_fit_a_texture_are_accepted() {
        let ok = (1824, 1920);
        for (video, target) in [(ok, ok), ((1, 1), (1, 1)), ((8192, 16384), (16384, 16384))] {
            assert!(check_eye_sizes(video, target).is_ok());
        }
        for size in [
            (0, 1920),
            (1824, 0),
            (16385, 1920),
            (1824, 16385),
            (u32::MAX, 1920),
        ] {
            assert!(check_eye_sizes(size, ok).is_err());
            assert!(check_eye_sizes(ok, size).is_err());
        }
        // Both eyes together are too wide, which the message has to show.
        let error = check_eye_sizes((8193, 1920), ok).unwrap_err();
        assert!(error.contains("16386x1920") && error.contains("16384x16384"));
    }

    #[test]
    fn the_closest_usable_refresh_rate_is_chosen() {
        let offered = [f32::NAN, 0., 72., 80., 120., f32::INFINITY];
        for (preferred, chosen) in [(72., 72.), (90., 80.), (100., 80.), (144., 120.), (0., 72.)] {
            assert_eq!(choose_refresh_rate(&offered, preferred), chosen);
        }
    }

    #[test]
    fn unusable_refresh_rates_are_ignored() {
        for rate in [0., 0.5, -90., 1e30, f32::NAN, f32::INFINITY] {
            assert_eq!(choose_refresh_rate(&[rate], 90.), 90.);
        }
        assert_eq!(choose_refresh_rate(&[], 0.), 1.);
    }

    #[test]
    fn only_a_usable_microphone_rate_is_taken_from_the_client() {
        for rate in [8000, 16000, 48000, 384_000] {
            assert_eq!(choose_microphone_rate(rate, 44100), rate);
        }
        for rate in [0, 50, 7999, 384_001, u32::MAX] {
            assert_eq!(choose_microphone_rate(rate, 44100), 44100);
        }
        assert_eq!(choose_microphone_rate(0, 0), 8000);
    }
}
