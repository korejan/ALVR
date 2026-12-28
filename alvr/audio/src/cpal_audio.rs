use alvr_common::prelude::*;
use alvr_session::{AudioConfig, AudioDeviceId, LinuxAudioBackend};
use alvr_sockets::{AUDIO, SenderBuffer, StreamReceiver, StreamSender};
use cpal::{
    BufferSize, Device, Sample, SampleFormat, StreamConfig, SupportedStreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use parking_lot::Mutex;
use rodio::Source;
use std::{
    collections::VecDeque,
    num::NonZero,
    sync::{Arc, mpsc as smpsc},
    thread,
};
use tokio::sync::mpsc as tmpsc;

#[cfg(windows)]
use cpal::platform::DeviceInner;
#[cfg(windows)]
use windows::Win32::{
    Media::Audio::{Endpoints::IAudioEndpointVolume, IMMDevice},
    System::Com::{CLSCTX_ALL, CoIncrementMTAUsage, CoTaskMemFree},
};

use crate::{AudioDeviceType, AudioDevicesList, get_next_frame_batch, receive_samples_loop};

const VIRTUAL_MICROPHONE_PAIRS: &[(&str, &str)] = &[
    ("CABLE Input", "CABLE Output"),
    ("VoiceMeeter Input", "VoiceMeeter Output"),
    ("VoiceMeeter Aux Input", "VoiceMeeter Aux Output"),
    ("VoiceMeeter VAIO3 Input", "VoiceMeeter VAIO3 Output"),
];

fn device_name(device: &Device) -> Result<String, cpal::Error> {
    device.description().map(|desc| desc.name().to_string())
}

#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn get_host(linux_backend: LinuxAudioBackend) -> StrResult<cpal::Host> {
    #[cfg(target_os = "linux")]
    return trace_err!(cpal::host_from_id(match linux_backend {
        LinuxAudioBackend::Alsa => cpal::HostId::Alsa,
        LinuxAudioBackend::Jack => cpal::HostId::Jack,
        LinuxAudioBackend::PipeWire => unreachable!(),
    }));
    #[cfg(not(target_os = "linux"))]
    return Ok(cpal::default_host());
}

pub fn get_devices_list(linux_backend: LinuxAudioBackend) -> StrResult<AudioDevicesList> {
    let host = get_host(linux_backend)?;

    let output = trace_err!(host.output_devices())?
        .filter_map(|d| device_name(&d).ok())
        .collect::<Vec<_>>();
    let input = trace_err!(host.input_devices())?
        .filter_map(|d| device_name(&d).ok())
        .collect::<Vec<_>>();

    Ok(AudioDevicesList { output, input })
}

pub struct CpalAudioDevice {
    inner: Device,

    device_type: AudioDeviceType,
}

impl CpalAudioDevice {
    pub fn new(
        linux_backend: LinuxAudioBackend,
        id: AudioDeviceId,
        device_type: AudioDeviceType,
    ) -> StrResult<Self> {
        let host = get_host(linux_backend)?;

        let device = match &id {
            AudioDeviceId::Default => match &device_type {
                AudioDeviceType::Output => host
                    .default_output_device()
                    .ok_or("No output audio device found")?,
                AudioDeviceType::Input => host
                    .default_input_device()
                    .ok_or("No input audio device found")?,
                AudioDeviceType::VirtualMicrophoneInput => trace_err!(host.output_devices())?
                    .find(|d| {
                        device_name(d).is_ok_and(|name| {
                            VIRTUAL_MICROPHONE_PAIRS
                                .iter()
                                .any(|(input_name, _)| name.contains(input_name))
                        })
                    })
                    .ok_or(
                        "VB-CABLE or Voice Meeter not found. \
                        Please install or reinstall either one",
                    )?,
                AudioDeviceType::VirtualMicrophoneOutput {
                    matching_input_device_name,
                } => {
                    let (_, output_name) = VIRTUAL_MICROPHONE_PAIRS
                        .iter()
                        .find(|(input_name, _)| matching_input_device_name.contains(input_name))
                        .ok_or(
                            "Selected input microphone device is unknown. \
                            Please manually select the matching output microphone device.",
                        )?;
                    trace_err!(host.input_devices())?
                        .find(|d| device_name(d).is_ok_and(|name| name.contains(output_name)))
                        .ok_or("Matching output microphone not found. Did you rename it?")?
                }
            },
            AudioDeviceId::Name(name_substring) => {
                let substring = name_substring.to_lowercase();
                trace_err!(host.devices())?
                    .find(|d| {
                        device_name(d).is_ok_and(|name| name.to_lowercase().contains(&substring))
                    })
                    .ok_or_else(|| {
                        format!("Cannot find audio device which name contains \"{name_substring}\"")
                    })?
            }
            AudioDeviceId::Index(index) => trace_err!(host.devices())?
                .nth(*index as usize - 1)
                .ok_or_else(|| format!("Cannot find audio device at index {index}"))?,
        };

        Ok(Self {
            inner: device,

            device_type,
        })
    }

    pub fn name(&self) -> StrResult<String> {
        trace_err!(device_name(&self.inner))
    }

    pub fn is_same_device(&self, other: &Self) -> StrResult<bool> {
        Ok(get_identity(&self.inner)? == get_identity(&other.inner)?)
    }
}

// Names may not be unique. cpal's `id()` and `device_by_id()` are no help: they leak memory on
// Windows and miss some ALSA devices.
#[cfg(not(windows))]
fn get_identity(device: &Device) -> StrResult<&Device> {
    Ok(device)
}

// The endpoint ID: cpal's `==` panics if Windows fails. The default device has the ID of the
// device it stands for.
#[cfg(windows)]
fn get_identity(device: &Device) -> StrResult<String> {
    unsafe {
        let id_pwstr = trace_err!(get_endpoint(device)?.GetId())?;
        let id_str = id_pwstr.to_string();
        CoTaskMemFree(Some(id_pwstr.0 as _));

        trace_err!(id_str)
    }
}

#[cfg(windows)]
fn get_endpoint(device: &Device) -> StrResult<IMMDevice> {
    // Initializes COM for all threads. Never undone, as any thread may still use a device.
    static IS_COM_ON: Mutex<bool> = Mutex::new(false);
    {
        let mut is_com_on = IS_COM_ON.lock();
        if !*is_com_on {
            trace_err!(unsafe { CoIncrementMTAUsage() })?;
            *is_com_on = true;
        }
    }

    match device.as_inner() {
        DeviceInner::Wasapi(device) => trace_none!(device.immdevice()),
        #[allow(unreachable_patterns)] // cpal has other hosts if their features are enabled
        _ => fmt_e!("Not a WASAPI device"),
    }
}

#[cfg(windows)]
pub fn get_windows_device_id(device: &CpalAudioDevice) -> StrResult<String> {
    get_identity(&device.inner)
}

fn get_stream_config(device: &CpalAudioDevice) -> StrResult<SupportedStreamConfig> {
    trace_err!(if device.device_type.is_output() {
        device
            .inner
            .default_output_config()
            .or_else(|_| device.inner.default_input_config())
    } else {
        device
            .inner
            .default_input_config()
            .or_else(|_| device.inner.default_output_config())
    })
}

fn get_capture_sample_format(config: &SupportedStreamConfig) -> StrResult<SampleFormat> {
    match config.sample_format() {
        format @ (SampleFormat::F32
        | SampleFormat::I16
        | SampleFormat::I24
        | SampleFormat::I32
        | SampleFormat::F64) => Ok(format),
        format => fmt_e!("Unsupported audio sample format {format}"),
    }
}

#[inline]
fn convert_capture_samples<T>(
    data: &cpal::Data,
    input_channels: u16,
    output_channels: u16,
    samples: &mut alvr_sockets::SendBufferLock<'_>,
    downmix: impl Fn(T, T) -> i16,
) where
    T: cpal::SizedSample,
    i16: cpal::FromSample<T>,
{
    if T::FORMAT == SampleFormat::I16 && input_channels == output_channels {
        samples.extend_from_slice(data.bytes());
        return;
    }

    let required_capacity = data.len() / input_channels as usize * output_channels as usize * 2;
    let current_len = samples.len();
    if samples.capacity() < required_capacity {
        samples.reserve(required_capacity - current_len);
    }

    let data = data.as_slice::<T>().unwrap();
    samples.resize(current_len + required_capacity, 0);
    let output = &mut samples[current_len..];
    if input_channels == 1 && output_channels == 2 {
        for (sample, frame) in data.iter().zip(output.chunks_exact_mut(4)) {
            let bytes = sample.to_sample::<i16>().to_ne_bytes();
            frame[..2].copy_from_slice(&bytes);
            frame[2..].copy_from_slice(&bytes);
        }
    } else if input_channels == 2 && output_channels == 1 {
        for (frame, sample) in data.chunks_exact(2).zip(output.chunks_exact_mut(2)) {
            sample.copy_from_slice(&downmix(frame[0], frame[1]).to_ne_bytes());
        }
    } else {
        for (sample, destination) in data.iter().zip(output.chunks_exact_mut(2)) {
            destination.copy_from_slice(&sample.to_sample::<i16>().to_ne_bytes());
        }
    }
}

#[inline(always)]
fn downmix_capture_samples<T: Sample>(left: T, right: T) -> i16
where
    f64: cpal::FromSample<T>,
{
    ((left.to_sample::<f64>() + right.to_sample::<f64>()) * 0.5).to_sample::<i16>()
}

// cpal passes ALSA S24_LE data through unchanged, without sign-extending the unused top byte of
// the 32-bit container, so only the low 24 bits are used, like I24::to_sample::<i16>() does.
// Same result as downmix_capture_samples for sign-extended samples, without the f64 round-trip.
#[inline(always)]
fn downmix_i24_capture_samples(left: cpal::I24, right: cpal::I24) -> i16 {
    let sign_extend = |sample: cpal::I24| (sample.inner() << 8) >> 8;
    ((sign_extend(left) + sign_extend(right)) / 512) as i16
}

#[inline]
fn convert_capture_data(
    data: &cpal::Data,
    input_channels: u16,
    output_channels: u16,
    samples: &mut alvr_sockets::SendBufferLock<'_>,
) {
    match data.sample_format() {
        SampleFormat::F32 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            |left: f32, right: f32| ((left + right) * 0.5).to_sample::<i16>(),
        ),
        SampleFormat::I16 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            |left: i16, right: i16| ((left as i32 + right as i32) / 2) as i16,
        ),
        SampleFormat::I24 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            downmix_i24_capture_samples,
        ),
        SampleFormat::I32 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            downmix_capture_samples::<i32>,
        ),
        SampleFormat::F64 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            downmix_capture_samples::<f64>,
        ),
        _ => unreachable!(),
    }
}

pub fn get_sample_rate(device: &CpalAudioDevice) -> StrResult<u32> {
    Ok(get_stream_config(device)?.sample_rate())
}

// Holds the very device it muted, as the default device can change meanwhile.
#[cfg(windows)]
struct MuteGuard(IAudioEndpointVolume);

#[cfg(windows)]
impl MuteGuard {
    // Also takes a device that is already muted, and unmutes it at the end: the mute can be left
    // over from a session that ended early.
    fn new(device: &CpalAudioDevice) -> StrResult<Self> {
        unsafe {
            let volume: IAudioEndpointVolume =
                trace_err!(get_endpoint(&device.inner)?.Activate(CLSCTX_ALL, None))?;
            trace_err!(volume.SetMute(true, std::ptr::null()))?;

            Ok(Self(volume))
        }
    }
}

#[cfg(windows)]
impl Drop for MuteGuard {
    fn drop(&mut self) {
        if let Err(e) = unsafe { self.0.SetMute(false, std::ptr::null()) } {
            warn!("Failed to unmute the output device: {e}");
        }
    }
}

#[cfg_attr(not(windows), allow(unused_variables))]
pub async fn record_audio_loop(
    device: CpalAudioDevice,
    channels_count: u16,
    mute: bool,
    mut sender: StreamSender<()>,
) -> StrResult {
    let config = get_stream_config(&device)?;

    if config.channels() > 2 {
        return fmt_e!(
            "Audio devices with more than 2 channels are not supported. {}",
            "Please turn off surround audio."
        );
    }

    let sample_format = get_capture_sample_format(&config)?;

    let stream_config = StreamConfig {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        buffer_size: BufferSize::Default,
    };

    // data_sender/receiver is the bridge between tokio and std thread
    let (data_sender, mut data_receiver) =
        tmpsc::unbounded_channel::<StrResult<SenderBuffer<()>>>();
    let (_shutdown_notifier, shutdown_receiver) = smpsc::channel::<()>();
    let (recycle_sender, recycle_receiver) = smpsc::channel::<SenderBuffer<()>>();

    let thread_callback = {
        let data_sender = data_sender.clone();
        move || {
            #[cfg(windows)]
            let _mute_guard = (mute && device.device_type.is_output()).then(|| {
                MuteGuard::new(&device)
                    .inspect_err(|e| warn!("Failed to mute the output device: {e}"))
            });

            let stream = trace_err!(device.inner.build_input_stream_raw(
                stream_config,
                sample_format,
                {
                    let data_sender = data_sender.clone();
                    move |data, _| {
                        // Get recycled buffer or create new one (grows organically like Vec)
                        let mut buffer = recycle_receiver
                            .try_recv()
                            .unwrap_or_else(|_| SenderBuffer::<()>::new(AUDIO, 0).unwrap());

                        // encode() clears buffer and returns lock to payload portion
                        let mut samples = buffer.encode(&()).unwrap();

                        convert_capture_data(data, config.channels(), channels_count, &mut samples);

                        drop(samples); // Release lock before sending
                        data_sender.send(Ok(buffer)).ok();
                    }
                },
                {
                    let data_sender = data_sender.clone();
                    move |e| match e.kind() {
                        // cpal 0.18 reports these through the error callback, but the stream
                        // keeps running, so don't stop recording. Xruns can be frequent (WASAPI
                        // loopback reports one every time a stream starts), so they aren't logged.
                        cpal::ErrorKind::Xrun => {}
                        cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged => {
                            warn!("Audio recording: {e}");
                        }
                        _ => {
                            data_sender
                                .send(fmt_e!("Error while recording audio: {e}"))
                                .ok();
                        }
                    }
                },
                None
            ))?;

            trace_err!(stream.play())?;

            shutdown_receiver.recv().ok();

            Ok(())
        }
    };

    // use a std thread to store the stream object. The stream object must be destroyed on the same
    // thread of creation.
    thread::spawn(move || {
        if let Err(e) = thread_callback() {
            data_sender.send(Err(e)).ok();
        }
    });

    // Receive pre-filled buffers from callback, send over network, recycle
    while let Some(maybe_buffer) = data_receiver.recv().await {
        let mut buffer = maybe_buffer?;
        sender.send_buffer_ref(&mut buffer).await.ok();
        recycle_sender.send(buffer).ok();
    }

    Ok(())
}

struct StreamingSource {
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    current_batch: Vec<f32>,
    current_batch_cursor: usize,
    channels_count: usize,
    sample_rate: u32,
    batch_frames_count: usize,
}

impl Source for StreamingSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> NonZero<u16> {
        NonZero::new(self.channels_count as u16).unwrap()
    }

    fn sample_rate(&self) -> NonZero<u32> {
        NonZero::new(self.sample_rate).unwrap()
    }

    fn total_duration(&self) -> Option<std::time::Duration> {
        None
    }
}

impl Iterator for StreamingSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if self.current_batch_cursor == 0 {
            get_next_frame_batch(
                &mut self.sample_buffer.lock(),
                self.channels_count,
                self.batch_frames_count,
                &mut self.current_batch,
            );
        }

        let sample = self.current_batch[self.current_batch_cursor];

        self.current_batch_cursor =
            (self.current_batch_cursor + 1) % (self.batch_frames_count * self.channels_count);

        Some(sample)
    }
}

pub async fn play_audio_loop(
    device: CpalAudioDevice,
    channels_count: u16,
    sample_rate: u32,
    config: AudioConfig,
    receiver: StreamReceiver<()>,
) -> StrResult {
    // Size of a chunk of frames. It corresponds to the duration if a fade-in/out in frames.
    let batch_frames_count = sample_rate as usize * config.batch_ms as usize / 1000;

    // Average buffer size in frames
    let average_buffer_frames_count =
        sample_rate as usize * config.average_buffering_ms as usize / 1000;

    let sample_buffer = Arc::new(Mutex::new(VecDeque::new()));

    // Store the stream in a thread (because !Send)
    let (_shutdown_notifier, shutdown_receiver) = smpsc::channel::<()>();
    thread::spawn({
        let sample_buffer = Arc::clone(&sample_buffer);
        move || -> StrResult {
            let stream = trace_err!(
                rodio::DeviceSinkBuilder::from_device(device.inner.clone())
                    .and_then(|b| b.open_stream())
            )?;

            let source = StreamingSource {
                sample_buffer,
                current_batch: Vec::with_capacity(batch_frames_count * channels_count as usize),
                current_batch_cursor: 0,
                channels_count: channels_count as _,
                sample_rate,
                batch_frames_count,
            };
            stream.mixer().add(source);

            shutdown_receiver.recv().ok();
            Ok(())
        }
    });

    receive_samples_loop(
        receiver,
        sample_buffer,
        channels_count as _,
        batch_frames_count,
        average_buffer_frames_count,
    )
    .await
}

#[cfg(test)]
#[path = "tests/cpal_tests.rs"]
mod tests;
