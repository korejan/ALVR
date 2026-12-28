use alvr_common::prelude::*;
use alvr_sockets::{SenderBuffer, StreamReceiver, StreamSender};
use parking_lot::Mutex;
use serde::Serialize;
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc as tmpsc,
    time::{self, Instant},
};

/// Time between tries to open a device. One that failed later than that is opened again at once, as
/// it had most likely worked until then.
pub const DEVICE_RETRY_INTERVAL: Duration = Duration::from_secs(3);

pub fn log_failure(what: &str, worked_for: Duration, failure: String, last_failure: &mut String) {
    if failure != *last_failure || worked_for > DEVICE_RETRY_INTERVAL {
        warn!("{what} stopped, trying again every few seconds: {failure}");
        *last_failure = failure;
    }
}

/// Plays a stream to its end with `play`, trying again when a device fails. The stream goes on
/// without sound meanwhile.
pub async fn play_with_retries(
    what: &str,
    receiver: &mut StreamReceiver<()>,
    mut play: impl AsyncFnMut(&mut StreamReceiver<()>) -> StrResult,
) -> StrResult {
    let mut last_failure = String::new();
    loop {
        let start = Instant::now();
        let failure = match play(receiver).await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        log_failure(what, start.elapsed(), failure, &mut last_failure);

        // Sound is dropped until then: a waiting packet keeps the whole block it was received into.
        let retry_at = start + DEVICE_RETRY_INTERVAL;
        while let Ok(packet) = time::timeout_at(retry_at, receiver.recv()).await {
            if packet.is_err() {
                return Ok(());
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
mod cpal_audio;

#[cfg(target_os = "linux")]
mod pipewire_audio;

#[derive(Serialize)]
pub struct AudioDevicesList {
    pub output: Vec<String>,
    pub input: Vec<String>,
}

#[derive(Clone)]
pub enum AudioDeviceType {
    Output,
    Input,

    // for the virtual microphone devices, input and output labels are swapped
    VirtualMicrophoneInput,
    VirtualMicrophoneOutput { matching_input_device_name: String },
}

impl AudioDeviceType {
    pub fn is_output(&self) -> bool {
        matches!(self, Self::Output | Self::VirtualMicrophoneInput)
    }
}

#[derive(Clone)]
pub enum AudioDevice {
    #[cfg(not(target_os = "android"))]
    Cpal(cpal_audio::CpalAudioDevice),
    #[cfg(target_os = "linux")]
    PipeWire(pipewire_audio::PipeWireAudioDevice),
    #[cfg(target_os = "android")]
    None,
}

impl AudioDevice {
    pub fn new(
        #[allow(unused_variables)] linux_backend: alvr_session::LinuxAudioBackend,
        #[allow(unused_variables)] id: alvr_session::AudioDeviceId,
        #[allow(unused_variables)] device_type: AudioDeviceType,
    ) -> StrResult<Self> {
        #[cfg(target_os = "linux")]
        return match linux_backend {
            alvr_session::LinuxAudioBackend::Alsa | alvr_session::LinuxAudioBackend::Jack => {
                cpal_audio::CpalAudioDevice::new(linux_backend, id, device_type).map(Self::Cpal)
            }
            alvr_session::LinuxAudioBackend::PipeWire => {
                pipewire_audio::PipeWireAudioDevice::new(id, device_type).map(Self::PipeWire)
            }
        };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return cpal_audio::CpalAudioDevice::new(linux_backend, id, device_type).map(Self::Cpal);
        #[cfg(target_os = "android")]
        return Ok(Self::None);
    }

    pub fn name(&self) -> StrResult<String> {
        match self {
            #[cfg(not(target_os = "android"))]
            Self::Cpal(d) => d.name(),
            #[cfg(target_os = "linux")]
            Self::PipeWire(d) => d.name(),
            #[cfg(target_os = "android")]
            Self::None => Ok("Android Audio".to_owned()),
        }
    }

    /// Looks up a setting's device again after it was removed. By index it must be the same device,
    /// as any other can have moved there.
    pub fn find_again(
        &self,
        linux_backend: alvr_session::LinuxAudioBackend,
        id: alvr_session::AudioDeviceId,
        device_type: AudioDeviceType,
    ) -> StrResult<Self> {
        match (self, &id) {
            #[cfg(not(target_os = "android"))]
            (Self::Cpal(d), alvr_session::AudioDeviceId::Index(_)) => {
                d.find_same(linux_backend, device_type).map(Self::Cpal)
            }
            #[cfg(target_os = "linux")]
            (Self::PipeWire(_), _) => Ok(self.clone()),
            _ => Self::new(linux_backend, id, device_type),
        }
    }

    #[allow(unreachable_patterns)]
    pub fn is_same_device(&self, other: &Self) -> StrResult<bool> {
        match (self, other) {
            #[cfg(not(target_os = "android"))]
            (Self::Cpal(d1), Self::Cpal(d2)) => d1.is_same_device(d2),
            #[cfg(target_os = "linux")]
            (Self::PipeWire(d1), Self::PipeWire(d2)) => d1.is_same_device(d2),
            #[cfg(target_os = "android")]
            (Self::None, Self::None) => Ok(true),
            _ => Ok(false),
        }
    }
}

pub fn get_devices_list(
    #[allow(unused_variables)] linux_backend: alvr_session::LinuxAudioBackend,
) -> StrResult<AudioDevicesList> {
    #[cfg(target_os = "linux")]
    return match linux_backend {
        alvr_session::LinuxAudioBackend::Alsa | alvr_session::LinuxAudioBackend::Jack => {
            cpal_audio::get_devices_list(linux_backend)
        }
        alvr_session::LinuxAudioBackend::PipeWire => pipewire_audio::get_devices_list(),
    };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    return cpal_audio::get_devices_list(linux_backend);
    #[cfg(target_os = "android")]
    return Ok(AudioDevicesList {
        output: vec![],
        input: vec![],
    });
}

/// Returns when the device fails or does not have the `agreed_rate`, as the default can change.
/// `sender` can be used again and keeps its packet count. `mute` has no effect with PipeWire.
#[cfg_attr(target_os = "android", allow(unused_variables))]
pub async fn record_audio_loop(
    device: AudioDevice,
    channels_count: u16,
    agreed_rate: u32,
    mute: bool,
    sender: &mut StreamSender<()>,
) -> StrResult {
    match device {
        #[cfg(not(target_os = "android"))]
        AudioDevice::Cpal(d) => {
            cpal_audio::record_audio_loop(d, channels_count, agreed_rate, mute, sender).await
        }
        #[cfg(target_os = "linux")]
        AudioDevice::PipeWire(d) => {
            pipewire_audio::record_audio_loop(d, channels_count, agreed_rate, mute, sender).await
        }
        #[cfg(target_os = "android")]
        AudioDevice::None => std::future::pending().await,
    }
}

#[cfg_attr(target_os = "android", allow(unused_variables))]
pub async fn play_audio_loop(
    device: AudioDevice,
    channels_count: u16,
    sample_rate: u32,
    config: alvr_session::AudioConfig,
    receiver: &mut StreamReceiver<()>,
) -> StrResult {
    match device {
        #[cfg(not(target_os = "android"))]
        AudioDevice::Cpal(d) => {
            cpal_audio::play_audio_loop(d, channels_count, sample_rate, config, receiver).await
        }
        #[cfg(target_os = "linux")]
        AudioDevice::PipeWire(d) => {
            pipewire_audio::play_audio_loop(d, channels_count, sample_rate, config, receiver).await
        }
        #[cfg(target_os = "android")]
        AudioDevice::None => std::future::pending().await,
    }
}

pub fn get_sample_rate(device: &AudioDevice) -> StrResult<u32> {
    match device {
        #[cfg(not(target_os = "android"))]
        AudioDevice::Cpal(d) => cpal_audio::get_sample_rate(d),
        #[cfg(target_os = "linux")]
        AudioDevice::PipeWire(p) => pipewire_audio::get_sample_rate(p),
        #[cfg(target_os = "android")]
        AudioDevice::None => Ok(48000),
    }
}

#[cfg(windows)]
pub fn get_windows_device_id(device: &AudioDevice) -> StrResult<String> {
    match device {
        AudioDevice::Cpal(d) => cpal_audio::get_windows_device_id(d),
    }
}

trait ToF32 {
    fn to_f32(self) -> f32;
}

#[cfg(not(target_os = "android"))]
impl ToF32 for i16 {
    #[inline(always)]
    fn to_f32(self) -> f32 {
        use cpal::Sample;
        self.to_sample()
    }
}

#[cfg(target_os = "android")]
impl ToF32 for i16 {
    #[inline(always)]
    fn to_f32(self) -> f32 {
        self as f32 / 32768.0
    }
}

// Audio callback. This is designed to be as less complex as possible. Still, when needed, this
// callback can render a fade-out autonomously.
#[inline]
pub fn get_next_frame_batch(
    sample_buffer: &mut VecDeque<f32>,
    channels_count: usize,
    batch_frames_count: usize,
    output_buffer: &mut Vec<f32>,
) {
    output_buffer.clear();

    if sample_buffer.len() / channels_count >= batch_frames_count {
        output_buffer.extend(sample_buffer.drain(0..batch_frames_count * channels_count));
        // fade-ins and cross-fades are rendered in the receive loop directly inside sample_buffer.
    } else {
        output_buffer.resize(batch_frames_count * channels_count, 0.);
    }
}

// Change the volume over the length of `samples`. `volume` gets the position, from 0 up to 1.
#[inline]
fn fade(samples: &mut [f32], channels_count: usize, volume: impl Fn(f32) -> f32) {
    let frames_count = samples.len() / channels_count;
    for (index, frame) in samples.chunks_exact_mut(channels_count).enumerate() {
        let volume = volume(index as f32 / frames_count as f32);
        for sample in frame {
            *sample *= volume;
        }
    }
}

// Queue a packet's samples for playback, or in the recovery buffer after an underflow or a loss.
#[inline]
fn push_packet_samples(
    sample_buffer: &mut VecDeque<f32>,
    recovery: &mut Vec<f32>,
    samples: impl Iterator<Item = f32>,
    had_packet_loss: bool,
    channels_count: usize,
    batch_frames_count: usize,
    average_buffer_frames_count: usize,
) {
    let batch_size = batch_frames_count * channels_count;
    let can_play_batch = sample_buffer.len() >= batch_size;

    // Once recovery has started, every packet goes to the recovery buffer until it is played
    // (after a loss the faded-out batch can still be waiting in the playback buffer).
    if can_play_batch && !had_packet_loss && recovery.is_empty() {
        sample_buffer.extend(samples);
        return;
    }

    if had_packet_loss {
        // debug!("Audio packet loss!");
        if !can_play_batch {
            sample_buffer.clear();
        } else if recovery.is_empty() {
            // Keep only the batch played next and fade it out, so the sound does not stop on a
            // step. (While recovering, only the batch the last loss faded out is left.)
            sample_buffer.truncate(batch_size);
            fade(sample_buffer.make_contiguous(), channels_count, |t| 1. - t);
        }
        recovery.clear();
    } else if recovery.is_empty() {
        // Less than a batch is left: recovery starts with it. (While already recovering, what is
        // left is older than what was recovered so far.)
        recovery.extend(sample_buffer.drain(..));
    }

    recovery.extend(samples);

    if recovery.len() > average_buffer_frames_count * channels_count + batch_size {
        fade(&mut recovery[..batch_size], channels_count, |t| t);

        // A faded-out batch that was not played yet is mixed with the fade-in (a cross-fade)
        // instead of being followed by it, so that it does not add to the buffered time.
        let overlap = sample_buffer.len();
        for (old, new) in sample_buffer.iter_mut().zip(recovery.iter()) {
            *old += *new;
        }
        sample_buffer.extend(recovery.drain(..).skip(overlap));
        // debug!("Audio recovered");
    }
}

const THREAD_ENDED: &str = "The audio thread ended unexpectedly";

/// Over two seconds of audio at 10 ms each, enough to reuse them after a network stall. Fixed, as
/// a queue that grows frees memory in the audio callback.
pub const MAX_RECYCLED_BUFFERS: usize = 256;

pub async fn send_recorded_samples_loop(
    recorded: &mut tmpsc::UnboundedReceiver<StrResult<SenderBuffer<()>>>,
    recycled: std::sync::mpsc::SyncSender<SenderBuffer<()>>,
    sender: &mut StreamSender<()>,
) -> StrResult {
    while let Some(maybe_buffer) = recorded.recv().await {
        let mut buffer = maybe_buffer?;
        sender.send_buffer_ref(&mut buffer).await.ok();
        recycled.try_send(buffer).ok(); // One too many is freed here.
    }

    Err(THREAD_ENDED.into())
}

/// Waits until the audio thread, which has the other end of `channel`, has closed its device, so
/// that it can be opened again at once.
#[cfg(not(target_os = "android"))]
async fn wait_for_thread_end<T>(channel: &mut tmpsc::UnboundedReceiver<T>) {
    let end = async { while channel.recv().await.is_some() {} };
    time::timeout(Duration::from_secs(1), end).await.ok();
}

// The receive loop is resposible for ensuring smooth transitions in case of disruptions (buffer
// underflow, overflow, packet loss). In case the computation takes too much time, the audio
// callback will gracefully handle an interruption, and the callback timing and sound wave
// continuity will not be affected.
// Returns Ok at the end of the stream, or the first of `device_failures` as an error.
pub async fn receive_samples_loop(
    receiver: &mut StreamReceiver<()>,
    device_failures: &mut tmpsc::UnboundedReceiver<String>,
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    channels_count: usize,
    batch_frames_count: usize,
    average_buffer_frames_count: usize,
) -> StrResult {
    // Pre-allocate for cross-fade operations (batch_frames_count * channels_count samples)
    let mut recovery_sample_buffer = Vec::with_capacity(batch_frames_count * channels_count);
    let mut had_packet_loss = false;
    let frame_size = 2 * channels_count;
    loop {
        let packet = tokio::select! {
            packet = receiver.recv() => packet,
            failure = device_failures.recv() => {
                return Err(failure.unwrap_or_else(|| THREAD_ENDED.into()));
            }
        };
        let Ok(packet) = packet else {
            return Ok(());
        };
        // Late or duplicate sound cannot be played anymore; its gap was already handled as a loss.
        if packet.is_late {
            continue;
        }
        // Only whole frames: half a frame would swap the channels of everything after it.
        let samples_size = packet.buffer.len() / frame_size * frame_size;
        // A packet without samples cannot start the recovery: its loss goes with the next one.
        had_packet_loss |= packet.had_packet_loss;
        if samples_size == 0 {
            continue;
        }
        let mut sample_buffer_ref = sample_buffer.lock();

        push_packet_samples(
            &mut sample_buffer_ref,
            &mut recovery_sample_buffer,
            packet.buffer[..samples_size]
                .chunks_exact(2)
                .map(|c| i16::from_ne_bytes([c[0], c[1]]).to_f32()),
            std::mem::take(&mut had_packet_loss),
            channels_count,
            batch_frames_count,
            average_buffer_frames_count,
        );

        // todo: use smarter policy with EventTiming
        let buffer_frames_size = sample_buffer_ref.len() / channels_count;
        if buffer_frames_size > 2 * average_buffer_frames_count + batch_frames_count {
            // debug!("Audio buffer overflow! size: {buffer_frames_size}");

            // Ensure we keep at least batch_frames_count for the cross-fade
            let target_frames = average_buffer_frames_count.max(batch_frames_count);
            let drain_count = (buffer_frames_size - target_frames) * channels_count;
            recovery_sample_buffer.clear();
            recovery_sample_buffer.extend(
                sample_buffer_ref
                    .iter()
                    .take(batch_frames_count * channels_count)
                    .copied(),
            );

            sample_buffer_ref.drain(0..drain_count);

            // Render a cross-fade.
            for f in 0..batch_frames_count {
                let volume = f as f32 / batch_frames_count as f32;
                for c in 0..channels_count {
                    let index = f * channels_count + c;
                    sample_buffer_ref[index] = sample_buffer_ref[index] * volume
                        + recovery_sample_buffer[index] * (1. - volume);
                }
            }
            // Samples left here would look like a recovery in progress.
            recovery_sample_buffer.clear();
        }
    }
}

#[cfg(test)]
mod receive_tests {
    use super::*;

    const CHANNELS: usize = 2;
    const BATCH: usize = 480; // 10 ms at 48 kHz
    const AVERAGE: usize = 2400; // 50 ms
    const PACKETS: usize = 100;

    // A slow ramp, so any jump between played frames (a click) stands out.
    fn ramp(frame: usize) -> f32 {
        0.2 + 0.6 * frame as f32 / (PACKETS * BATCH) as f32
    }

    fn packet(index: usize) -> Vec<f32> {
        (0..BATCH)
            .flat_map(|f| std::iter::repeat_n(ramp(index * BATCH + f), CHANNELS))
            .collect()
    }

    // Play a stream in which the packets listed in `lost` never arrive. The audio callback takes
    // one batch per packet interval. Returns the left channel of what was played.
    fn play(lost: &[usize]) -> Vec<f32> {
        let mut sample_buffer = VecDeque::new();
        let mut recovery = Vec::new();
        let mut output = Vec::new();
        let mut played = Vec::new();
        let mut had_packet_loss = false;

        for index in 0..PACKETS {
            if lost.contains(&index) {
                had_packet_loss = true;
            } else {
                push_packet_samples(
                    &mut sample_buffer,
                    &mut recovery,
                    packet(index).into_iter(),
                    had_packet_loss,
                    CHANNELS,
                    BATCH,
                    AVERAGE,
                );
                had_packet_loss = false;
            }

            get_next_frame_batch(&mut sample_buffer, CHANNELS, BATCH, &mut output);
            played.extend(output.iter().step_by(CHANNELS));
        }

        played
    }

    // The fade-out and fade-in after a loss overlap; in sequence a small buffer would overflow.
    #[test]
    fn recovery_does_not_add_the_faded_batch_to_the_buffer() {
        let average = BATCH; // 10 ms
        let mut sample_buffer = VecDeque::new();
        let mut recovery = Vec::new();
        let mut push = |buffer: &mut VecDeque<f32>, index, lost| {
            push_packet_samples(
                buffer,
                &mut recovery,
                packet(index).into_iter(),
                lost,
                CHANNELS,
                BATCH,
                average,
            )
        };
        for index in 0..3 {
            push(&mut sample_buffer, index, false);
        }
        assert_eq!(sample_buffer.len(), 3 * BATCH * CHANNELS);
        // A loss, then packets arriving faster than they are played.
        for index in 4..7 {
            push(&mut sample_buffer, index, index == 4);
        }
        let frames = sample_buffer.len() / CHANNELS;
        // Exactly the overflow limit; one after the other it would be a batch more.
        assert_eq!(frames, 2 * average + BATCH);
        // The cross-fade keeps the level: no sample is louder than the sound itself.
        assert!(sample_buffer.iter().all(|s| (0. ..=0.8).contains(s)));
    }

    fn largest_step(played: &[f32]) -> f32 {
        played
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0., f32::max)
    }

    // Skip the start of playback (the first fade-in comes out of the initial silence).
    fn after_startup(played: &[f32]) -> &[f32] {
        &played[10 * BATCH..]
    }

    #[test]
    fn steady_stream_plays_without_steps() {
        let played = play(&[]);
        assert!(largest_step(after_startup(&played)) < 0.005);
        assert!(after_startup(&played).iter().all(|&sample| sample > 0.19));
    }

    #[test]
    fn a_lost_packet_does_not_click() {
        let played = play(&[40]);
        let step = largest_step(after_startup(&played));
        assert!(step < 0.005, "largest step between two frames: {step}");
    }

    #[test]
    fn samples_are_never_played_out_of_order() {
        // After the loss, let the buffer run dry (a second gap) and see what comes out.
        let played = play(&[40, 43, 44, 45, 46, 47, 48]);
        let played = after_startup(&played);

        // Wherever playback is at full volume (not inside a fade), the ramp only goes up.
        let mut highest: f32 = 0.;
        for window in played.chunks(BATCH) {
            let level = window[BATCH - 1];
            if level > 0.19 {
                assert!(
                    level >= highest,
                    "played {level} after {highest}: stale samples came back"
                );
                highest = level;
            }
        }
    }

    // Two losses before the callback runs again: the batch it plays next is faded out only once.
    #[test]
    fn a_second_loss_does_not_fade_twice() {
        let after_losses = |losses: &[usize]| {
            let mut sample_buffer = VecDeque::new();
            let mut recovery = Vec::new();
            for index in 0..10 {
                push_packet_samples(
                    &mut sample_buffer,
                    &mut recovery,
                    packet(index).into_iter(),
                    losses.contains(&index),
                    CHANNELS,
                    BATCH,
                    AVERAGE,
                );
            }
            sample_buffer
        };
        assert_eq!(after_losses(&[8]).len(), BATCH * CHANNELS);
        assert_eq!(after_losses(&[8, 9]), after_losses(&[8]));
    }

    // The PipeWire callback can take less than a batch. What it leaves of the faded-out batch is
    // older than the packets collected since the loss: it must not be put behind them.
    #[test]
    fn what_a_short_callback_leaves_is_not_played_later() {
        let mut sample_buffer = VecDeque::new();
        let mut recovery = Vec::new();
        for index in 0..11 {
            if index == 9 {
                let mut output = Vec::new();
                get_next_frame_batch(&mut sample_buffer, CHANNELS, BATCH / 2, &mut output);
            }
            push_packet_samples(
                &mut sample_buffer,
                &mut recovery,
                packet(index).into_iter(),
                index == 8,
                CHANNELS,
                BATCH,
                AVERAGE,
            );
        }
        let since_the_loss: Vec<f32> = (8..11).flat_map(packet).collect();
        assert_eq!(recovery, since_the_loss);
    }

    #[test]
    fn a_packet_after_a_loss_is_not_left_behind() {
        let mut sample_buffer: VecDeque<f32> = VecDeque::new();
        let mut recovery = Vec::new();
        let mut push = |sample_buffer: &mut VecDeque<f32>, index: usize, lost: bool| {
            push_packet_samples(
                sample_buffer,
                &mut recovery,
                packet(index).into_iter(),
                lost,
                CHANNELS,
                BATCH,
                AVERAGE,
            )
        };
        for index in 0..10 {
            push(&mut sample_buffer, index, false);
        }

        // packet 10 is lost; 11 and 12 arrive before the callback runs again
        push(&mut sample_buffer, 11, true);
        push(&mut sample_buffer, 12, false);
        let newest_playable = sample_buffer.back().copied().unwrap_or(0.);
        drop(push);
        assert!(
            recovery.is_empty() || newest_playable < recovery[0],
            "packet 12 was queued for playback while packet 11 waits in the recovery buffer"
        );
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use alvr_common::log;
    use alvr_sockets::{AUDIO, SenderBuffer, StreamSocket, StreamSocketBuilder};
    use std::net::{IpAddr, Ipv4Addr};

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    // A stream whose packets have all arrived, so that the paused clock can run on.
    async fn stream(packets: usize) -> (Arc<StreamSocket>, StreamReceiver<()>) {
        use alvr_session::{SocketBufferSize::Default, SocketProtocol::Tcp};
        let listener = StreamSocketBuilder::listen_for_server(0, Tcp, Default, Default)
            .await
            .unwrap();
        let StreamSocketBuilder::Tcp(tcp_listener) = &listener else {
            unreachable!()
        };
        let port = tcp_listener.local_addr().unwrap().port();
        let (server, client) = tokio::join!(
            StreamSocketBuilder::connect_to_client(LOCALHOST, port, 0, Tcp, 0, Default, Default),
            listener.accept_from_server(LOCALHOST, 0)
        );
        let (server, client) = (server.unwrap(), Arc::new(client.unwrap()));
        let receiver = client.subscribe_to_stream(AUDIO).await.unwrap();
        let mut sender = server.request_stream(AUDIO).await.unwrap();
        for _ in 0..packets {
            let mut buffer = SenderBuffer::<()>::new(AUDIO, 0).unwrap();
            buffer.encode(&()).unwrap();
            sender.send_buffer(buffer).await.unwrap();
        }
        let socket = Arc::clone(&client);
        let receive_loop = tokio::spawn(async move { socket.receive_loop().await });
        let arrival = std::time::Instant::now(); // not the paused clock
        while receiver.backlog() < packets {
            assert!(
                arrival.elapsed() < Duration::from_secs(5),
                "packets missing"
            );
            tokio::task::yield_now().await;
        }
        receive_loop.abort();
        receive_loop.await.unwrap_err();
        (client, receiver)
    }

    // Plays with devices that fail after the given ms, and one more. Returns when each was opened,
    // in ms, and how many packets were waiting then.
    async fn play(receiver: &mut StreamReceiver<()>, devices: &[u64]) -> Vec<(u128, usize)> {
        let start = Instant::now();
        let opened = Mutex::new(vec![]);
        let play = async |receiver: &mut StreamReceiver<()>| {
            let count = {
                let mut opened = opened.lock();
                opened.push((start.elapsed().as_millis(), receiver.backlog()));
                opened.len()
            };
            let Some(works_for) = devices.get(count - 1) else {
                return Ok(());
            };
            time::sleep(Duration::from_millis(*works_for)).await;
            fmt_e!("device {count} failed")
        };
        play_with_retries("Test", receiver, play).await.unwrap();
        opened.into_inner()
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_device_is_opened_again() {
        let (_socket, mut receiver) = stream(100).await;
        // A try every 3 s, dropping the sound of meanwhile, or at once if it had worked for longer.
        let opened = play(&mut receiver, &[0, 0, 2000, 5000]).await;
        assert_eq!(
            opened,
            [(0, 100), (3000, 0), (6000, 0), (9000, 0), (14000, 0)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_dead_audio_thread_is_a_failure() {
        let (_socket, mut receiver) = stream(0).await;
        let (_, mut failures) = tmpsc::unbounded_channel();
        let buffer = Default::default();
        let play = receive_samples_loop(&mut receiver, &mut failures, buffer, 2, 480, 960);
        let result = time::timeout(Duration::from_secs(1), play).await;
        assert!(result.is_ok_and(|result| result.is_err()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_stream_ends_the_retries() {
        let (socket, mut receiver) = stream(10).await;
        let mut socket = Some(socket);
        let start = Instant::now();
        let play = async |_: &mut StreamReceiver<()>| {
            socket.take(); // the stream ends after the packets that wait
            fmt_e!("no device")
        };
        let result = play_with_retries("Test", &mut receiver, play).await;
        assert!(result.is_ok());
        assert!(start.elapsed() < DEVICE_RETRY_INTERVAL);
    }

    #[test]
    fn the_same_failure_is_logged_once() {
        static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        struct Logger;
        impl log::Log for Logger {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                let line = record.args().to_string();
                if line.starts_with("Logged") {
                    LOGGED.lock().push(line);
                }
            }
            fn flush(&self) {}
        }
        log::set_logger(&Logger).unwrap();
        log::set_max_level(log::LevelFilter::Warn);

        let mut last_failure = String::new();
        let mut fail = |seconds, failure: &str| {
            let worked_for = Duration::from_secs(seconds);
            log_failure("Logged", worked_for, failure.into(), &mut last_failure);
        };
        for (seconds, failure) in [(0, "a"), (0, "a"), (2, "a"), (0, "b"), (0, "b"), (4, "b")] {
            fail(seconds, failure);
        }
        // a, then b, then b again as the device had worked in between
        let logged = LOGGED.lock();
        let failures: Vec<_> = logged.iter().map(|line| &line[line.len() - 1..]).collect();
        assert_eq!(failures, ["a", "b", "b"]);
    }
}
