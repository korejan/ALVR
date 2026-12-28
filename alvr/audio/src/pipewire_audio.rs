//! PipeWire audio backend for Linux.
//!
//! This module provides audio capture and playback functionality using the PipeWire
//! multimedia framework. It integrates with the existing audio infrastructure
//! and provides native support for modern Linux audio stacks.
//!
//! # Architecture
//!
//! Both capture and playback spawn a dedicated thread running a PipeWire main loop.
//! Communication between the async runtime and PipeWire threads uses:
//! - `pw::channel` for shutdown signaling (async -> PipeWire)
//! - `tokio::sync::mpsc` for audio data (capture only) and stream failures (PipeWire -> async)
//! - `Arc<Mutex<VecDeque<f32>>>` for shared sample buffer (playback only)

use std::{
    cell::RefCell,
    collections::VecDeque,
    io::Cursor,
    mem,
    rc::Rc,
    sync::{Arc, mpsc as smpsc},
    thread,
    time::Duration,
};

const VIRTUAL_MIC_NODE_NAME: &str = "ALXR-Microphone";
const VIRTUAL_MIC_DESCRIPTION: &str = "ALXR Microphone";

const CAPTURE_START_TIMEOUT: Duration = Duration::from_secs(3);

use alvr_common::prelude::*;
use alvr_session::AudioConfig;
use alvr_sockets::{AUDIO, SenderBuffer, StreamReceiver, StreamSender};
use parking_lot::Mutex;
use pipewire::{
    self as pw,
    context::ContextRc,
    main_loop::MainLoopRc,
    spa::{
        param::audio::{AudioFormat, AudioInfoRaw},
        pod::{Object, Pod, Property, Value, serialize::PodSerializer},
        sys::{
            SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR, SPA_AUDIO_CHANNEL_MONO,
            SPA_AUDIO_MAX_CHANNELS, SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format,
        },
        utils::Direction,
    },
    stream::{StreamFlags, StreamRc, StreamState},
    types::ObjectType,
};
use pipewire::{
    core::CoreRc,
    link::Link as PwLink,
    node::Node as PwNode,
    proxy::{Proxy, ProxyListener, ProxyListenerLocalBuilder, ProxyT},
};
use tokio::sync::mpsc as tmpsc;

use crate::{
    AudioDeviceType, AudioDevicesList, MAX_RECYCLED_BUFFERS, get_next_frame_batch,
    receive_samples_loop, send_recorded_samples_loop, wait_for_thread_end,
};

/// Zero-sized shutdown signal sent to PipeWire threads.
struct Shutdown;

/// RAII guard that sends a shutdown signal on drop.
///
/// This ensures the PipeWire thread exits cleanly even if the async task
/// is cancelled or panics.
struct ShutdownSender(pw::channel::Sender<Shutdown>);

impl Drop for ShutdownSender {
    fn drop(&mut self) {
        let _ = self.0.send(Shutdown);
    }
}

/// Represents a PipeWire audio device.
///
/// Capturing an `Output` records the sink's monitor. Playing to a `VirtualMicrophoneInput` creates
/// a virtual source that applications can select.
#[derive(Clone)]
pub struct PipeWireAudioDevice {
    name: String,
    device_type: AudioDeviceType,
    /// `node.name` to connect to, or `None` for the session manager's default.
    target: Option<String>,
}

impl PipeWireAudioDevice {
    /// Creates a new PipeWire audio device wrapper.
    pub fn new(id: alvr_session::AudioDeviceId, device_type: AudioDeviceType) -> StrResult<Self> {
        let (name, target) = match id {
            alvr_session::AudioDeviceId::Default => ("Default".to_string(), None),
            alvr_session::AudioDeviceId::Name(name) => (name.clone(), Some(name)),
            alvr_session::AudioDeviceId::Index(idx) => {
                warn!(
                    "PipeWire backend does not support device selection by index ({idx}), \
                     using default device"
                );
                (format!("Device {idx}"), None)
            }
        };

        Ok(Self {
            name,
            device_type,
            target,
        })
    }

    /// Returns the device name.
    pub fn name(&self) -> StrResult<String> {
        Ok(self.name.clone())
    }

    /// Checks if two devices refer to the same audio endpoint.
    pub fn is_same_device(&self, other: &Self) -> StrResult<bool> {
        Ok(self.name == other.name)
    }
}

/// Returns the list of available audio devices.
///
/// Currently returns only "Default" since PipeWire handles device routing
/// at the session manager level. Users configure routing externally.
#[inline(always)]
pub fn get_devices_list() -> StrResult<AudioDevicesList> {
    Ok(AudioDevicesList {
        output: vec!["Default".to_string()],
        input: vec!["Default".to_string()],
    })
}

fn connect_to_pipewire() -> StrResult<(MainLoopRc, ContextRc, CoreRc)> {
    pw::init();

    let mainloop =
        MainLoopRc::new(None).map_err(|e| format!("Failed to create PipeWire main loop: {e}"))?;
    let context = ContextRc::new(&mainloop, None)
        .map_err(|e| format!("Failed to create PipeWire context: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("Failed to connect to PipeWire: {e}"))?;

    Ok((mainloop, context, core))
}

/// Returns the sample rate for the given device.
///
/// Returns 48000 Hz as the default, which is widely supported and matches
/// PipeWire's typical default configuration.
#[inline(always)]
pub fn get_sample_rate(_device: &PipeWireAudioDevice) -> StrResult<u32> {
    Ok(48000)
}

fn audio_position(channels: usize) -> Option<&'static str> {
    match channels {
        1 => Some("[ MONO ]"),
        2 => Some("[ FL FR ]"),
        _ => None,
    }
}

#[derive(Default)]
struct MicLinkState {
    /// Not found by name, as other nodes can have the same one.
    vmic_id: Option<u32>,
    /// Input ports, as (node, port, channel): of all nodes until `vmic_id` is known.
    vmic_in_ports: Vec<(u32, u32, String)>,
    stream_out_ports: Vec<(u32, String)>,
    links: Vec<(ProxyListener, PwLink)>,
}

/// Pairs each output port with a free input port: of the same channel, else the first one left.
fn pair_ports(out_ports: &[(u32, String)], in_ports: &[(u32, u32, String)]) -> Vec<(u32, u32)> {
    let mut in_ports = in_ports.iter().collect::<VecDeque<_>>();
    let pairs = out_ports.iter().map_while(|(out_port, channel)| {
        let same = in_ports.iter().position(|(.., c)| c == channel);
        let (_, in_port, _) = in_ports.remove(same.unwrap_or(0))?;
        Some((*out_port, *in_port))
    });
    pairs.collect()
}

fn try_link_mic_feed(
    state: &mut MicLinkState,
    core: &CoreRc,
    stream_node: u32,
    channels: usize,
    fail: &(impl Fn(String) + Clone + 'static),
) {
    let Some(vmic_id) = state.vmic_id else {
        return;
    };
    let (out_ports, in_ports) = (&state.stream_out_ports, &state.vmic_in_ports);
    if out_ports.len() < channels || in_ports.len() < channels {
        return;
    }

    for (out_port, in_port) in pair_ports(out_ports, in_ports) {
        let link_props = pw::properties::properties! {
            "link.output.node" => stream_node.to_string(),
            "link.output.port" => out_port.to_string(),
            "link.input.node" => vmic_id.to_string(),
            "link.input.port" => in_port.to_string(),
        };
        match core.create_object::<PwLink>("link-factory", &link_props) {
            Ok(link) => {
                debug!("Virtual mic: linked port {out_port} -> {in_port}");
                let listener = watch_proxy(link.upcast_ref(), "Virtual microphone link", fail);
                state.links.push((listener.register(), link));
            }
            Err(e) => {
                fail(format!("Failed to link the virtual microphone: {e}"));
                return;
            }
        }
    }
}

/// Losing the object is a failure: the stream stays connected, but nothing hears it.
fn watch_proxy<'a>(
    proxy: &'a Proxy,
    what: &'static str,
    fail: &(impl Fn(String) + Clone + 'static),
) -> ProxyListenerLocalBuilder<'a> {
    let (removed, error) = (fail.clone(), fail.clone());
    proxy
        .add_listener_local()
        .removed(move || removed(format!("{what} was removed")))
        .error(move |_seq, res, message| error(format!("{what} failed: {message} ({res})")))
}

/// Build an audio format POD for PipeWire stream negotiation.
///
/// Creates a serialized POD object containing audio format parameters
/// that PipeWire uses to negotiate the stream format.
fn build_audio_format_pod(
    buffer: &mut [u8],
    format: AudioFormat,
    sample_rate: u32,
    channels: u32,
) -> Result<usize, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(format);
    audio_info.set_rate(sample_rate);
    audio_info.set_channels(channels);

    let mut position = [0u32; SPA_AUDIO_MAX_CHANNELS as usize];
    match channels {
        1 => position[0] = SPA_AUDIO_CHANNEL_MONO,
        2 => {
            position[0] = SPA_AUDIO_CHANNEL_FL;
            position[1] = SPA_AUDIO_CHANNEL_FR;
        }
        _ => (),
    }
    audio_info.set_position(position);

    let properties: Vec<Property> = audio_info.into();
    let object = Object {
        type_: SPA_TYPE_OBJECT_Format,
        id: SPA_PARAM_EnumFormat,
        properties,
    };

    let (cursor, _) =
        PodSerializer::serialize(Cursor::new(&mut buffer[..]), &Value::Object(object))
            .map_err(|e| format!("Failed to serialize audio format POD: {e:?}"))?;

    Ok(cursor.position() as usize)
}

/// Record audio using PipeWire.
///
/// Captures what an output device plays, or what an input device records. PipeWire converts the
/// sample rate. Muting is not supported yet.
pub async fn record_audio_loop(
    device: PipeWireAudioDevice,
    channels_count: u16,
    sample_rate: u32,
    _mute: bool,
    sender: &mut StreamSender<()>,
) -> StrResult {
    // The server's game audio is what the output device plays, not a microphone.
    let capture_sink = device.device_type.is_output();
    // "-1" means the default sink, also after it changes. Not left out, as EasyEffects moves
    // captures without a target to its microphone.
    let target = device.target.or(capture_sink.then(|| "-1".into()));

    let (data_tx, mut data_rx) = tmpsc::unbounded_channel::<StrResult<SenderBuffer<()>>>();
    let (shutdown_tx, shutdown_rx) = pw::channel::channel::<Shutdown>();
    let (recycle_tx, recycle_rx) = smpsc::sync_channel::<SenderBuffer<()>>(MAX_RECYCLED_BUFFERS);

    thread::spawn(move || {
        if let Err(e) = run_capture_loop(
            channels_count,
            sample_rate,
            capture_sink,
            target,
            data_tx.clone(),
            recycle_rx,
            shutdown_rx,
        ) {
            data_tx.send(fmt_e!("PipeWire capture error: {e}")).ok();
        }
    });

    // Guard ensures shutdown is sent even if this async task is cancelled
    let shutdown_tx = ShutdownSender(shutdown_tx);

    let result = send_recorded_samples_loop(&mut data_rx, recycle_tx, sender).await;

    drop(shutdown_tx);
    wait_for_thread_end(&mut data_rx).await;

    result
}

/// Runs the PipeWire capture loop on a dedicated thread.
///
/// This function blocks until shutdown is signaled or an error occurs.
/// Audio data is sent through `data_tx` as raw bytes in S16LE format.
fn run_capture_loop(
    channels_count: u16,
    sample_rate: u32,
    capture_sink: bool,
    target: Option<String>,
    data_tx: tmpsc::UnboundedSender<StrResult<SenderBuffer<()>>>,
    recycle_rx: smpsc::Receiver<SenderBuffer<()>>,
    shutdown_rx: pw::channel::Receiver<Shutdown>,
) -> StrResult {
    let (mainloop, _context, core) = connect_to_pipewire()?;

    // Stream properties for session manager routing and identification
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => if capture_sink { "Game" } else { "Communication" },
        *pw::keys::NODE_NAME => "ALXR Audio Capture",
        *pw::keys::APP_NAME => "ALXR",
    };
    if capture_sink {
        props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
    }
    if let Some(target) = &target {
        // If the target does not exist, the session manager uses the default device.
        props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
    }

    let stream = StreamRc::new(core, "alxr-audio-capture", props)
        .map_err(|e| format!("Failed to create PipeWire stream: {e}"))?;

    // Attach shutdown receiver to quit main loop when signaled
    let _shutdown = shutdown_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |_| mainloop.quit()
    });

    let _listener = stream
        .add_local_listener::<()>()
        .state_changed({
            let mainloop = mainloop.clone();
            let data_tx = data_tx.clone();
            move |_, _, old, new| {
                debug!("PipeWire capture: {old:?} -> {new:?}");
                if let Some(failure) = stream_failure(&new) {
                    data_tx.send(Err(failure)).ok();
                    mainloop.quit();
                }
            }
        })
        .process(move |stream, _| {
            let Some(mut pw_buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = pw_buffer.datas_mut().first_mut() else {
                return;
            };

            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;

            if let Some(audio_data) = data.data()
                && size > 0
                && offset + size <= audio_data.len()
            {
                let mut buffer = recycle_rx
                    .try_recv()
                    .unwrap_or_else(|_| SenderBuffer::<()>::new(AUDIO, size).unwrap());
                buffer
                    .encode(&())
                    .unwrap()
                    .extend_from_slice(&audio_data[offset..offset + size]);
                let _ = data_tx.send(Ok(buffer));
            }
        })
        .register()
        .map_err(|e| format!("Failed to register stream listener: {e}"))?;

    // Build and connect with audio format
    let mut pod_buffer = [0u8; 1024];
    let pod_size = build_audio_format_pod(
        &mut pod_buffer,
        AudioFormat::S16LE,
        sample_rate,
        channels_count.into(),
    )?;
    let pod = Pod::from_bytes(&pod_buffer[..pod_size]).ok_or("Failed to create Pod from bytes")?;

    // AUTOCONNECT: Let session manager route to default device
    // MAP_BUFFERS: Map buffer memory for direct access
    // RT_PROCESS: Enable real-time processing in the audio thread
    let flags = StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS;
    stream
        .connect(Direction::Input, None, flags, &mut [pod])
        .map_err(|e| format!("Failed to connect PipeWire capture stream: {e}"))?;

    // Only a warning, as the sound still starts once PipeWire answers.
    let timer = mainloop.loop_().add_timer({
        let stream = stream.clone();
        move |_| {
            let state = stream.state();
            if state != StreamState::Streaming {
                warn!(
                    "No sound from PipeWire yet ({state:?}): it does not answer, or there is no \
                    device to capture"
                );
            }
        }
    });
    timer
        .update_timer(Some(CAPTURE_START_TIMEOUT), None)
        .into_result()
        .map_err(|e| format!("Failed to start PipeWire timer: {e}"))?;

    info!("PipeWire capture stream connected");
    mainloop.run();
    info!("PipeWire capture loop exited");

    // Before the listener is dropped: only newer versions of PipeWire then wait for its process
    // callback, which runs on another thread.
    stream.disconnect().ok();
    Ok(())
}

/// Why the stream cannot go on in this state, if so. Being unconnected at first is no change.
fn stream_failure(new_state: &StreamState) -> Option<String> {
    match new_state {
        StreamState::Error(e) => Some(format!("PipeWire stream error: {e}")),
        StreamState::Unconnected => Some("Connection to PipeWire lost".into()),
        _ => None,
    }
}

/// Play audio using PipeWire.
pub async fn play_audio_loop(
    device: PipeWireAudioDevice,
    channels_count: u16,
    sample_rate: u32,
    config: AudioConfig,
    receiver: &mut StreamReceiver<()>,
) -> StrResult {
    let batch_frames_count = sample_rate as usize * config.batch_ms as usize / 1000;
    let average_buffer_frames_count =
        sample_rate as usize * config.average_buffering_ms as usize / 1000;

    let sample_buffer = Arc::new(Mutex::new(VecDeque::new()));
    let sample_buffer_clone = Arc::clone(&sample_buffer);

    let channels = channels_count as usize;

    let (shutdown_tx, shutdown_rx) = pw::channel::channel::<Shutdown>();
    let (failure_tx, mut failure_rx) = tmpsc::unbounded_channel();

    thread::spawn(move || {
        if let Err(e) = run_playback_loop(
            channels,
            sample_rate,
            batch_frames_count,
            device,
            sample_buffer_clone,
            failure_tx.clone(),
            shutdown_rx,
        ) {
            failure_tx
                .send(format!("PipeWire playback error: {e}"))
                .ok();
        }
    });

    // Guard ensures shutdown is sent even if this async task is cancelled
    let shutdown_tx = ShutdownSender(shutdown_tx);

    let result = receive_samples_loop(
        receiver,
        &mut failure_rx,
        sample_buffer,
        channels_count as _,
        batch_frames_count,
        average_buffer_frames_count,
    )
    .await;

    drop(shutdown_tx);
    wait_for_thread_end(&mut failure_rx).await;

    result
}

/// Runs the PipeWire playback loop on a dedicated thread.
///
/// This function blocks until shutdown is signaled or an error occurs.
/// Audio samples are read from the shared `sample_buffer` and written
/// to PipeWire in F32LE format.
fn run_playback_loop(
    channels: usize,
    sample_rate: u32,
    batch_frames_count: usize,
    device: PipeWireAudioDevice,
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    failure_tx: tmpsc::UnboundedSender<String>,
    shutdown_rx: pw::channel::Receiver<Shutdown>,
) -> StrResult {
    let virtual_mic = matches!(
        device.device_type,
        AudioDeviceType::VirtualMicrophoneInput | AudioDeviceType::VirtualMicrophoneOutput { .. }
    );

    let (mainloop, _context, core) = connect_to_pipewire()?;

    let fail = {
        let mainloop = mainloop.clone();
        move |failure: String| {
            failure_tx.send(failure).ok();
            mainloop.quit();
        }
    };

    // The node lives in the PipeWire daemon: in this process, "Audio/Source/Virtual" streams crash
    // PipeWire 1.6.8, and SteamVR with it. It is destroyed when this connection closes.
    let vmic_node: Option<PwNode> = if virtual_mic {
        let mut vmic_props = pw::properties::properties! {
            "factory.name" => "support.null-audio-sink",
            *pw::keys::NODE_NAME => VIRTUAL_MIC_NODE_NAME,
            *pw::keys::NODE_DESCRIPTION => VIRTUAL_MIC_DESCRIPTION,
            *pw::keys::MEDIA_CLASS => "Audio/Source/Virtual",
            *pw::keys::NODE_VIRTUAL => "true",
            // Above most sinks (about 1000), whose monitor is the default source of WirePlumber
            // before 0.5.14 if there is no microphone, and below ALSA and Bluetooth microphones
            // (above 1500). Sources without a priority, such as network ones, count as 0.
            *pw::keys::PRIORITY_SESSION => "1500",
        };
        if let Some(position) = audio_position(channels) {
            vmic_props.insert("audio.position", position);
        }
        let node = core
            .create_object::<PwNode>("adapter", &vmic_props)
            .map_err(|e| format!("Failed to create virtual microphone node: {e}"))?;
        Some(node)
    } else {
        None
    };

    // Stream properties for session manager routing and identification
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => if virtual_mic { "Communication" } else { "Game" },
        *pw::keys::NODE_NAME => if virtual_mic { "ALXR Mic Feed" } else { "ALXR Audio Playback" },
        *pw::keys::APP_NAME => "ALXR",
    };
    if !virtual_mic && let Some(target) = &device.target {
        props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
    }

    let stream = StreamRc::new(core.clone(), "alxr-audio-playback", props)
        .map_err(|e| format!("Failed to create PipeWire stream: {e}"))?;

    // The session manager does not connect playback streams to sources, so link the ports here.
    let _mic_link_listeners = if let Some(node) = &vmic_node {
        let registry = core
            .get_registry_rc()
            .map_err(|e| format!("Failed to get PipeWire registry: {e}"))?;
        let state = Rc::new(RefCell::new(MicLinkState::default()));
        let try_link = {
            let core = core.clone();
            let stream = stream.clone();
            let fail = fail.clone();
            move |state: &mut MicLinkState| {
                try_link_mic_feed(state, &core, stream.node_id(), channels, &fail);
            }
        };
        let node_listener = watch_proxy(node.upcast_ref(), "Virtual microphone", &fail)
            .bound({
                let state = Rc::clone(&state);
                let try_link = try_link.clone();
                move |id| {
                    let mut state = state.borrow_mut();
                    state.vmic_id = Some(id);
                    state.vmic_in_ports.retain(|(node, ..)| *node == id);
                    try_link(&mut state);
                }
            })
            .register();
        let registry_listener = registry
            .add_listener_local()
            .global({
                let stream = stream.clone();
                move |global| {
                    let Some(props) = global.props else {
                        return;
                    };
                    let mut state = state.borrow_mut();
                    if global.type_ != ObjectType::Port || !state.links.is_empty() {
                        return;
                    }
                    let Some(node_id) = props.get("node.id").and_then(|v| v.parse::<u32>().ok())
                    else {
                        return;
                    };
                    let channel = props.get("audio.channel").unwrap_or("UNK");
                    match props.get("port.direction") {
                        Some("in") if state.vmic_id.is_none_or(|id| id == node_id) => {
                            state
                                .vmic_in_ports
                                .push((node_id, global.id, channel.to_string()));
                        }
                        Some("out") if node_id == stream.node_id() => {
                            state
                                .stream_out_ports
                                .push((global.id, channel.to_string()));
                        }
                        _ => return,
                    }
                    try_link(&mut state);
                }
            })
            .register();
        Some((node_listener, registry_listener, registry))
    } else {
        None
    };

    // Attach shutdown receiver to quit main loop when signaled
    let _shutdown = shutdown_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |_| mainloop.quit()
    });

    // Pre-allocate temp buffer with expected capacity to avoid reallocations in RT callback
    let initial_capacity = batch_frames_count * channels;
    let mut temp = Vec::<f32>::with_capacity(initial_capacity);
    let bytes_per_sample = mem::size_of::<f32>();
    let bytes_per_frame = channels * bytes_per_sample;

    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(move |_, _, old, new| {
            debug!("PipeWire playback: {old:?} -> {new:?}");
            if let Some(failure) = stream_failure(&new) {
                fail(failure);
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };

            let Some(audio_data) = data.data() else {
                return;
            };

            let max_frames = audio_data.len() / bytes_per_frame;
            if max_frames == 0 {
                return;
            }

            let frames_to_write = batch_frames_count.min(max_frames);

            get_next_frame_batch(
                &mut sample_buffer.lock(),
                channels,
                frames_to_write,
                &mut temp,
            );

            let bytes_to_write = mem::size_of_val(temp.as_slice());

            // SAFETY: temp is a Vec<f32> with valid alignment, read as bytes. The size is that of
            // its contents.
            let sample_bytes: &[u8] =
                unsafe { std::slice::from_raw_parts(temp.as_ptr() as *const u8, bytes_to_write) };

            let copy_len = bytes_to_write.min(audio_data.len());
            audio_data[..copy_len].copy_from_slice(&sample_bytes[..copy_len]);

            let chunk = data.chunk_mut();
            *chunk.size_mut() = copy_len as u32;
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = bytes_per_frame as i32;
        })
        .register()
        .map_err(|e| format!("Failed to register stream listener: {e}"))?;

    // Build and connect with audio format
    let mut pod_buffer = [0u8; 1024];
    let pod_size = build_audio_format_pod(
        &mut pod_buffer,
        AudioFormat::F32LE,
        sample_rate,
        channels as u32,
    )?;
    let pod = Pod::from_bytes(&pod_buffer[..pod_size]).ok_or("Failed to create Pod from bytes")?;

    // AUTOCONNECT: Let session manager route to default device. Not for the virtual mic feed, which
    //   is linked manually.
    // MAP_BUFFERS: Map buffer memory for direct access
    // RT_PROCESS: Enable real-time processing in the audio thread
    let mut flags = StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS;
    if !virtual_mic {
        flags |= StreamFlags::AUTOCONNECT;
    }
    stream
        .connect(Direction::Output, None, flags, &mut [pod])
        .map_err(|e| format!("Failed to connect PipeWire playback stream: {e}"))?;

    info!("PipeWire playback stream connected");
    mainloop.run();
    info!("PipeWire playback loop exited");

    // Before the listener is dropped, as in `run_capture_loop`.
    stream.disconnect().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_port_is_linked_to_one_of_its_own() {
        let pairs = |out_channels: &[&str], in_channels: &[&str]| {
            let out_ports = (0..).zip(out_channels.iter().map(|c| c.to_string()));
            let in_ports = (10..).zip(in_channels.iter().map(|c| c.to_string()));
            let in_ports = in_ports.map(|(port, channel)| (99, port, channel));
            pair_ports(
                &out_ports.collect::<Vec<_>>(),
                &in_ports.collect::<Vec<_>>(),
            )
        };
        assert_eq!(pairs(&["FL", "FR"], &["FR", "FL"]), [(0, 11), (1, 10)]);
        assert_eq!(pairs(&["MONO"], &["UNK"]), [(0, 10)]);
        let unknown = ["UNK"; 3];
        assert_eq!(pairs(&unknown, &unknown), [(0, 10), (1, 11), (2, 12)]);
        assert_eq!(pairs(&unknown, &["UNK"]), [(0, 10)]);
    }
}
