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
    collections::VecDeque,
    io::Cursor,
    mem,
    sync::{Arc, mpsc as smpsc},
    thread,
};

use alvr_common::prelude::*;
use alvr_session::AudioConfig;
use alvr_sockets::{AUDIO, SenderBuffer, StreamReceiver, StreamSender};
use parking_lot::Mutex;
use pipewire::{
    self as pw,
    context::ContextRc,
    core::CoreRc,
    main_loop::MainLoopRc,
    spa::{
        param::audio::{AudioFormat, AudioInfoRaw},
        pod::{Object, Pod, Property, Value, serialize::PodSerializer},
        sys::{SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format},
        utils::Direction,
    },
    stream::{StreamFlags, StreamRc, StreamState},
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
/// Note: PipeWire handles actual device routing at the session manager level
/// (e.g., WirePlumber). This struct stores the requested device identifier,
/// but actual routing is configured externally via tools like pavucontrol or qpwgraph.
#[derive(Clone)]
pub struct PipeWireAudioDevice {
    name: String,
    #[allow(dead_code)]
    device_type: AudioDeviceType,
}

impl PipeWireAudioDevice {
    /// Creates a new PipeWire audio device wrapper.
    ///
    /// The device ID is stored for reference, but actual device routing is handled
    /// by PipeWire's session manager. Streams connect to the default device and
    /// users can reroute via external tools.
    pub fn new(id: alvr_session::AudioDeviceId, device_type: AudioDeviceType) -> StrResult<Self> {
        let name = match id {
            alvr_session::AudioDeviceId::Default => "Default".to_string(),
            alvr_session::AudioDeviceId::Name(name) => name,
            alvr_session::AudioDeviceId::Index(idx) => format!("Device {idx}"),
        };

        Ok(Self { name, device_type })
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
/// Captures audio from the default input device and sends it through the provided sender. PipeWire
/// converts the sample rate.
pub async fn record_audio_loop(
    _device: PipeWireAudioDevice,
    channels_count: u16,
    sample_rate: u32,
    _mute: bool,
    sender: &mut StreamSender<()>,
) -> StrResult {
    let (data_tx, mut data_rx) = tmpsc::unbounded_channel::<StrResult<SenderBuffer<()>>>();
    let (shutdown_tx, shutdown_rx) = pw::channel::channel::<Shutdown>();
    let (recycle_tx, recycle_rx) = smpsc::sync_channel::<SenderBuffer<()>>(MAX_RECYCLED_BUFFERS);

    thread::spawn(move || {
        if let Err(e) = run_capture_loop(
            channels_count,
            sample_rate,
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
    data_tx: tmpsc::UnboundedSender<StrResult<SenderBuffer<()>>>,
    recycle_rx: smpsc::Receiver<SenderBuffer<()>>,
    shutdown_rx: pw::channel::Receiver<Shutdown>,
) -> StrResult {
    let (mainloop, _context, core) = connect_to_pipewire()?;

    // Stream properties for session manager routing and identification
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_NAME => "ALXR Audio Capture",
        *pw::keys::APP_NAME => "ALXR",
    };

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
///
/// Receives audio samples and plays them through the default output device.
pub async fn play_audio_loop(
    _device: PipeWireAudioDevice,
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
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    failure_tx: tmpsc::UnboundedSender<String>,
    shutdown_rx: pw::channel::Receiver<Shutdown>,
) -> StrResult {
    let (mainloop, _context, core) = connect_to_pipewire()?;

    let fail = {
        let mainloop = mainloop.clone();
        move |failure: String| {
            failure_tx.send(failure).ok();
            mainloop.quit();
        }
    };

    // Stream properties for session manager routing and identification
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Game",
        *pw::keys::NODE_NAME => "ALXR Audio Playback",
        *pw::keys::APP_NAME => "ALXR",
    };

    let stream = StreamRc::new(core, "alxr-audio-playback", props)
        .map_err(|e| format!("Failed to create PipeWire stream: {e}"))?;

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

    // AUTOCONNECT: Let session manager route to default device
    // MAP_BUFFERS: Map buffer memory for direct access
    // RT_PROCESS: Enable real-time processing in the audio thread
    let flags = StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS;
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
