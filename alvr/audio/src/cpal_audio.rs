use alvr_common::prelude::*;
use alvr_session::{AudioConfig, AudioDeviceId, LinuxAudioBackend};
use alvr_sockets::{AUDIO, SenderBuffer, StreamReceiver, StreamSender};
use cpal::{
    Device, Sample, SampleFormat, SupportedStreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use parking_lot::Mutex;
use rodio::Source;
use std::{
    collections::VecDeque,
    iter,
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

use crate::{
    AudioDeviceType, AudioDevicesList, MAX_RECYCLED_BUFFERS, get_next_frame_batch,
    receive_samples_loop, send_recorded_samples_loop, wait_for_thread_end,
};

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

#[derive(Clone)]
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

    pub fn find_same(
        &self,
        linux_backend: LinuxAudioBackend,
        device_type: AudioDeviceType,
    ) -> StrResult<Self> {
        let identity = get_identity(&self.inner)?;
        let inner = trace_err!(get_host(linux_backend)?.devices())?
            .find(|d| get_identity(d).is_ok_and(|id| id == identity))
            .ok_or("The audio device chosen by index is gone")?;

        Ok(Self { inner, device_type })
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

// rodio's errors only name the step that failed, the reason is in their source.
fn with_sources(error: impl std::error::Error) -> String {
    let sources = iter::successors(error.source(), |e| e.source());
    sources.fold(error.to_string(), |message, e| format!("{message}: {e}"))
}

fn get_stream_config(device: &CpalAudioDevice) -> StrResult<SupportedStreamConfig> {
    let output: fn(&Device) -> _ = Device::default_output_config;
    let input: fn(&Device) -> _ = Device::default_input_config;
    let (first, other) = if device.device_type.is_output() {
        (output, input)
    } else {
        (input, output)
    };

    // Some devices only have the other direction. Different errors are both shown, as they do not
    // always tell which one has the reason: ALSA reports a missing direction as a missing device.
    trace_err!(
        first(&device.inner).or_else(|e| match other(&device.inner) {
            Err(other_e) if other_e != e => Err(format!("{e} / {other_e}")),
            config => config.map_err(|e| e.to_string()),
        })
    )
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

// `samples` has to be empty.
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

    let data = data.as_slice::<T>().unwrap();
    let bytes_count = data.len() / input_channels as usize * output_channels as usize * 2;
    samples.resize(bytes_count, 0);
    if input_channels == 1 && output_channels == 2 {
        for (sample, frame) in data.iter().zip(samples.chunks_exact_mut(4)) {
            let bytes = sample.to_sample::<i16>().to_ne_bytes();
            frame[..2].copy_from_slice(&bytes);
            frame[2..].copy_from_slice(&bytes);
        }
    } else if input_channels == 2 && output_channels == 1 {
        for (frame, sample) in data.chunks_exact(2).zip(samples.chunks_exact_mut(2)) {
            sample.copy_from_slice(&downmix(frame[0], frame[1]).to_ne_bytes());
        }
    } else {
        for (sample, destination) in data.iter().zip(samples.chunks_exact_mut(2)) {
            destination.copy_from_slice(&sample.to_sample::<i16>().to_ne_bytes());
        }
    }
}

// Averages as i32 and keeps the upper 16 bits. This also drops the unused top byte of I24, which
// cpal passes on from ALSA S24_LE without sign extension.
#[inline(always)]
fn downmix_integers<T: Sample>(left: T, right: T) -> i16
where
    i32: cpal::FromSample<T>,
{
    let sum = i64::from(left.to_sample::<i32>()) + i64::from(right.to_sample::<i32>());
    (sum / (1 << 17)) as i16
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
            downmix_integers::<i16>,
        ),
        SampleFormat::I24 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            downmix_integers::<cpal::I24>,
        ),
        SampleFormat::I32 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            downmix_integers::<i32>,
        ),
        SampleFormat::F64 => convert_capture_samples(
            data,
            input_channels,
            output_channels,
            samples,
            |left: f64, right: f64| ((left + right) * 0.5).to_sample::<i16>(),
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

fn is_stream_failure(error: &cpal::Error) -> bool {
    match error.kind() {
        // Too frequent to log: WASAPI loopback reports one every time a stream starts.
        cpal::ErrorKind::Xrun => false,
        cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged => {
            warn!("Audio stream: {error}");
            false
        }
        _ => true,
    }
}

#[cfg_attr(not(windows), allow(unused_variables))]
pub async fn record_audio_loop(
    device: CpalAudioDevice,
    channels_count: u16,
    agreed_rate: u32,
    mute: bool,
    sender: &mut StreamSender<()>,
) -> StrResult {
    // data_sender/receiver is the bridge between tokio and std thread
    let (data_sender, mut data_receiver) =
        tmpsc::unbounded_channel::<StrResult<SenderBuffer<()>>>();
    let (shutdown_notifier, shutdown_receiver) = smpsc::channel::<()>();
    let (recycle_sender, recycle_receiver) =
        smpsc::sync_channel::<SenderBuffer<()>>(MAX_RECYCLED_BUFFERS);

    let thread_callback = {
        let data_sender = data_sender.clone();
        move || -> StrResult {
            let config = get_stream_config(&device)?;

            if config.sample_rate() != agreed_rate {
                return fmt_e!(
                    "The sample rate is now {} Hz instead of {agreed_rate} Hz",
                    config.sample_rate()
                );
            }

            if config.channels() > 2 {
                return fmt_e!(
                    "Audio devices with more than 2 channels are not supported. \
                    Please turn off surround audio."
                );
            }

            let sample_format = get_capture_sample_format(&config)?;

            #[cfg(windows)]
            let _mute_guard = (mute && device.device_type.is_output()).then(|| {
                MuteGuard::new(&device)
                    .inspect_err(|e| warn!("Failed to mute the output device: {e}"))
            });

            let stream = trace_err!(device.inner.build_input_stream_raw(
                config.config(),
                sample_format,
                {
                    let data_sender = data_sender.clone();
                    move |data, _| {
                        let frames_count = data.len() / config.channels() as usize;
                        let size = frames_count * channels_count as usize * 2;
                        let mut buffer = recycle_receiver
                            .try_recv()
                            .unwrap_or_else(|_| SenderBuffer::<()>::new(AUDIO, size).unwrap());

                        convert_capture_data(
                            data,
                            config.channels(),
                            channels_count,
                            &mut buffer.encode(&()).unwrap(),
                        );

                        data_sender.send(Ok(buffer)).ok();
                    }
                },
                move |e| {
                    if is_stream_failure(&e) {
                        data_sender
                            .send(fmt_e!("Error while recording audio: {e}"))
                            .ok();
                    }
                },
                None
            ))?;

            trace_err!(stream.play())?;

            shutdown_receiver.recv().ok();

            Ok(())
        }
    };

    // Using a device can block, so a std thread does it and holds the stream.
    thread::spawn(move || {
        if let Err(e) = thread_callback() {
            data_sender.send(Err(e)).ok();
        }
    });

    let result = send_recorded_samples_loop(&mut data_receiver, recycle_sender, sender).await;

    drop(shutdown_notifier);
    wait_for_thread_end(&mut data_receiver).await;

    result
}

fn buffered_source(
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    channels_count: u16,
    sample_rate: u32,
    batch_frames_count: usize,
) -> impl Source {
    let mut batch = Vec::with_capacity(batch_frames_count * channels_count as usize);
    let mut cursor = 0;
    let samples = iter::from_fn(move || {
        if cursor == batch.len() {
            get_next_frame_batch(
                &mut sample_buffer.lock(),
                channels_count as _,
                batch_frames_count,
                &mut batch,
            );
            cursor = 0;
        }
        let sample = batch[cursor];
        cursor += 1;

        Some(sample)
    });

    rodio::source::from_iter(
        samples,
        NonZero::new(channels_count).unwrap(),
        NonZero::new(sample_rate).unwrap(),
    )
}

pub async fn play_audio_loop(
    device: CpalAudioDevice,
    channels_count: u16,
    sample_rate: u32,
    config: AudioConfig,
    receiver: &mut StreamReceiver<()>,
) -> StrResult {
    // Size of a chunk of frames. It corresponds to the duration of a fade-in/out in frames.
    let batch_frames_count = sample_rate as usize * config.batch_ms as usize / 1000;

    // Average buffer size in frames
    let average_buffer_frames_count =
        sample_rate as usize * config.average_buffering_ms as usize / 1000;

    let sample_buffer = Arc::new(Mutex::new(VecDeque::new()));

    let (shutdown_notifier, shutdown_receiver) = smpsc::channel::<()>();
    let (failure_sender, mut failure_receiver) = tmpsc::unbounded_channel();
    let thread_callback = {
        let sample_buffer = Arc::clone(&sample_buffer);
        let failure_sender = failure_sender.clone();
        move || -> StrResult {
            let error_callback = move |e| {
                if is_stream_failure(&e) {
                    let failure = format!("Error while playing audio: {e}");
                    failure_sender.send(failure).ok();
                }
            };
            let mut stream = trace_err!(
                rodio::DeviceSinkBuilder::from_device(device.inner)
                    .and_then(|b| b.with_error_callback(error_callback).open_stream())
                    .map_err(with_sources)
            )?;

            stream.log_on_drop(false); // It would print to stderr.
            stream.mixer().add(buffered_source(
                sample_buffer,
                channels_count,
                sample_rate,
                batch_frames_count,
            ));

            shutdown_receiver.recv().ok();
            Ok(())
        }
    };
    thread::spawn(move || {
        if let Err(e) = thread_callback() {
            failure_sender.send(e).ok();
        }
    });

    let result = receive_samples_loop(
        receiver,
        &mut failure_receiver,
        sample_buffer,
        channels_count as _,
        batch_frames_count,
        average_buffer_frames_count,
    )
    .await;

    drop(shutdown_notifier);
    wait_for_thread_end(&mut failure_receiver).await;

    result
}

#[cfg(test)]
#[path = "tests/cpal_tests.rs"]
mod tests;
