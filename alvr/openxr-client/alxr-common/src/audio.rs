use alvr_audio::{DEVICE_RETRY_INTERVAL, log_failure};
use alvr_common::prelude::*;
use alvr_session::AudioConfig;
use alvr_sockets::{StreamReceiver, StreamSender};
use std::thread;
use tokio::{
    sync::oneshot,
    time::{self, Instant},
};

/// Sends the microphone, or nothing while it cannot be opened. Ends when it comes back with another
/// sample rate than the server was told, which takes a new connection.
pub async fn microphone_loop(told_rate: StrResult<u32>, mut sender: StreamSender<()>) -> StrResult {
    let mut last_failure = String::new();
    let agreed_rate = told_rate.as_ref().ok().copied();
    let mut sample_rate = told_rate;
    loop {
        let start = Instant::now();
        let recording = match sample_rate {
            Ok(rate) if agreed_rate == Some(rate) => record_audio_loop(rate, &mut sender).await,
            Ok(rate) => {
                warn!("Microphone sample rate is now {rate} Hz, reconnecting");
                return Ok(());
            }
            Err(e) => Err(e),
        };
        if let Err(failure) = recording {
            log_failure("Microphone", start.elapsed(), failure, &mut last_failure);
        }

        time::sleep_until(start + DEVICE_RETRY_INTERVAL).await;
        sample_rate = query_input_sample_rate().await;
    }
}

// On its own thread: this can take half a second, which would hold up the sockets.
async fn query_input_sample_rate() -> StrResult<u32> {
    let (sender, receiver) = oneshot::channel();
    thread::spawn(move || sender.send(get_input_sample_rate()).ok());
    trace_err!(receiver.await)?
}

pub async fn game_audio_loop(
    sample_rate: u32,
    config: AudioConfig,
    mut receiver: StreamReceiver<()>,
) -> StrResult {
    let play = async move |receiver: &mut StreamReceiver<()>| {
        play_audio_loop(sample_rate, config, receiver).await
    };
    alvr_audio::play_with_retries("Game audio", &mut receiver, play).await
}

#[cfg(target_os = "android")]
mod android {
    use alvr_common::prelude::*;
    use alvr_session::AudioConfig;
    use alvr_sockets::{AUDIO, SenderBuffer, StreamReceiver, StreamSender};
    use oboe::{
        AudioInputCallback, AudioInputStreamSafe, AudioOutputCallback, AudioOutputStreamSafe,
        AudioStream, AudioStreamBase, AudioStreamBuilder, DataCallbackResult, InputPreset, Mono,
        PerformanceMode, SampleRateConversionQuality, Stereo, Usage,
    };
    use parking_lot::Mutex;
    use std::{
        collections::VecDeque,
        sync::{Arc, mpsc as smpsc},
        thread,
        time::Duration,
    };
    use tokio::sync::mpsc as tmpsc;

    // Batch duration in milliseconds for client-side microphone capture.
    // 10ms at 48kHz = 480 frames = 960 bytes, which fits well under the network MTU.
    const MIC_BATCH_MS: u32 = 10;

    // Ample for Oboe's error thread to start or return. It can use a plain pointer to the stream,
    // which must not be dropped before (see AudioStreamBuilder::openStreamInternal).
    const ERROR_THREAD_TIME: Duration = Duration::from_millis(50);

    // Runs the stream until `shutdown` is closed. `error_handling` gets a message from each of its
    // two error callbacks.
    fn run_stream(
        stream: &mut impl AudioStream,
        shutdown: smpsc::Receiver<()>,
        error_handling: smpsc::Receiver<()>,
    ) -> StrResult {
        let started = trace_err!(stream.start());
        if started.is_ok() {
            shutdown.recv().ok();
        }

        // Note: Oboe crahes if stream.stop() is NOT called on AudioPlayer
        // This call gets stuck if the headset goes to sleep, but finishes when the headset wakes up
        stream.stop_with_timeout(0).ok();
        if error_handling.recv_timeout(ERROR_THREAD_TIME).is_ok() {
            error_handling.recv().ok();
            thread::sleep(ERROR_THREAD_TIME);
        }

        started
    }

    struct RecorderCallback {
        sender: tmpsc::UnboundedSender<StrResult<SenderBuffer<()>>>,
        recycle_receiver: smpsc::Receiver<SenderBuffer<()>>,
        error_handling: smpsc::Sender<()>,
    }

    impl AudioInputCallback for RecorderCallback {
        type FrameType = (i16, Mono);

        fn on_audio_ready(
            &mut self,
            _: &mut dyn AudioInputStreamSafe,
            frames: &[i16],
        ) -> DataCallbackResult {
            let data = bytemuck::cast_slice(frames);
            let mut buffer = self
                .recycle_receiver
                .try_recv()
                .unwrap_or_else(|_| SenderBuffer::<()>::new(AUDIO, data.len()).unwrap());
            // encode() clears buffer and returns lock to payload portion
            buffer.encode(&()).unwrap().extend_from_slice(data);
            self.sender.send(Ok(buffer)).ok();

            DataCallbackResult::Continue
        }

        fn on_error_before_close(&mut self, _: &mut dyn AudioInputStreamSafe, _: oboe::Error) {
            self.error_handling.send(()).ok();
        }

        fn on_error_after_close(&mut self, _: &mut dyn AudioInputStreamSafe, error: oboe::Error) {
            let message = fmt_e!("Error while recording audio: {error:?}");
            self.sender.send(message).ok();
            self.error_handling.send(()).ok();
        }
    }

    #[inline(always)]
    fn get_input_audio_stream_builder() -> AudioStreamBuilder<oboe::Input, oboe::Mono, i16> {
        AudioStreamBuilder::default()
            .set_shared()
            .set_performance_mode(PerformanceMode::LowLatency)
            .set_sample_rate_conversion_quality(SampleRateConversionQuality::Fastest)
            .set_mono()
            .set_i16()
            .set_input()
            .set_usage(Usage::VoiceCommunication)
            .set_input_preset(InputPreset::VoiceCommunication)
    }

    #[inline(always)]
    pub fn get_input_sample_rate() -> StrResult<u32> {
        let stream = trace_err!(get_input_audio_stream_builder().open_stream())?;
        Ok(stream.get_sample_rate() as u32)
    }

    pub async fn record_audio_loop(sample_rate: u32, sender: &mut StreamSender<()>) -> StrResult {
        let (_shutdown_notifier, shutdown_receiver) = smpsc::channel::<()>();
        let (data_sender, mut data_receiver) = tmpsc::unbounded_channel();
        let (recycle_sender, recycle_receiver) =
            smpsc::sync_channel::<SenderBuffer<()>>(alvr_audio::MAX_RECYCLED_BUFFERS);

        let batch_frames_count = (sample_rate * MIC_BATCH_MS / 1000) as i32;

        let (error_sender, error_receiver) = smpsc::channel();
        let callback_sender = data_sender.clone();
        let thread_callback = move || -> StrResult {
            let mut stream = trace_err!(
                get_input_audio_stream_builder()
                    .set_frames_per_callback(batch_frames_count)
                    .set_callback(RecorderCallback {
                        sender: callback_sender,
                        recycle_receiver,
                        error_handling: error_sender,
                    })
                    .open_stream()
            )?;

            let device_rate = stream.get_sample_rate() as u32;
            if device_rate != sample_rate {
                return fmt_e!(
                    "The sample rate is now {device_rate} Hz instead of {sample_rate} Hz"
                );
            }

            run_stream(&mut stream, shutdown_receiver, error_receiver)
        };
        thread::spawn(move || {
            if let Err(e) = thread_callback() {
                data_sender.send(Err(e)).ok();
            }
        });

        // Receive pre-filled buffers from callback, send over network, recycle
        alvr_audio::send_recorded_samples_loop(&mut data_receiver, recycle_sender, sender).await
    }

    struct PlayerCallback {
        sample_buffer: Arc<Mutex<VecDeque<f32>>>,
        batch_frames_count: usize,
        temp_buffer: Vec<f32>,
        failure_sender: tmpsc::UnboundedSender<String>,
        error_handling: smpsc::Sender<()>,
    }

    impl AudioOutputCallback for PlayerCallback {
        type FrameType = (f32, Stereo);

        fn on_audio_ready(
            &mut self,
            _: &mut dyn AudioOutputStreamSafe,
            out_frames: &mut [(f32, f32)],
        ) -> DataCallbackResult {
            debug_assert_eq!(
                out_frames.len(),
                self.batch_frames_count,
                "Oboe callback buffer size mismatch"
            );
            alvr_audio::get_next_frame_batch(
                &mut *self.sample_buffer.lock(),
                2,
                self.batch_frames_count,
                &mut self.temp_buffer,
            );

            for f in 0..out_frames.len() {
                out_frames[f] = (self.temp_buffer[f * 2], self.temp_buffer[f * 2 + 1]);
            }

            DataCallbackResult::Continue
        }

        fn on_error_before_close(&mut self, _: &mut dyn AudioOutputStreamSafe, _: oboe::Error) {
            self.error_handling.send(()).ok();
        }

        fn on_error_after_close(&mut self, _: &mut dyn AudioOutputStreamSafe, error: oboe::Error) {
            let failure = format!("Error while playing audio: {error:?}");
            self.failure_sender.send(failure).ok();
            self.error_handling.send(()).ok();
        }
    }
    pub async fn play_audio_loop(
        sample_rate: u32,
        config: AudioConfig,
        receiver: &mut StreamReceiver<()>,
    ) -> StrResult {
        let batch_frames_count = sample_rate as usize * config.batch_ms as usize / 1000;
        let average_buffer_frames_count =
            sample_rate as usize * config.average_buffering_ms as usize / 1000;

        let sample_buffer = Arc::new(Mutex::new(VecDeque::new()));

        // store the stream in a thread (because !Send) and extract the playback handle
        let (_shutdown_notifier, shutdown_receiver) = smpsc::channel::<()>();
        let (failure_sender, mut failure_receiver) = tmpsc::unbounded_channel();
        let (error_sender, error_receiver) = smpsc::channel();
        let thread_callback = {
            let sample_buffer = Arc::clone(&sample_buffer);
            let failure_sender = failure_sender.clone();
            move || -> StrResult {
                let mut stream = trace_err!(
                    AudioStreamBuilder::default()
                        .set_exclusive()
                        .set_performance_mode(PerformanceMode::LowLatency)
                        .set_sample_rate(sample_rate as _)
                        .set_sample_rate_conversion_quality(SampleRateConversionQuality::Fastest)
                        .set_stereo()
                        .set_f32()
                        .set_frames_per_callback(batch_frames_count as _)
                        .set_output()
                        .set_usage(Usage::Game)
                        .set_callback(PlayerCallback {
                            sample_buffer,
                            batch_frames_count,
                            temp_buffer: Vec::with_capacity(batch_frames_count * 2),
                            failure_sender,
                            error_handling: error_sender,
                        })
                        .open_stream()
                )?;

                run_stream(&mut stream, shutdown_receiver, error_receiver)
            }
        };
        thread::spawn(move || {
            if let Err(e) = thread_callback() {
                failure_sender.send(e).ok();
            }
        });

        alvr_audio::receive_samples_loop(
            receiver,
            &mut failure_receiver,
            sample_buffer,
            2,
            batch_frames_count,
            average_buffer_frames_count,
        )
        .await
    }
}
#[cfg(target_os = "android")]
pub use android::*;

#[cfg(not(target_os = "android"))]
mod non_android {
    use alvr_audio::{AudioDevice, AudioDeviceType};
    use alvr_common::prelude::*;
    use alvr_session::{AudioConfig, AudioDeviceId, LinuxAudioBackend};
    use alvr_sockets::{StreamReceiver, StreamSender};

    #[inline(always)]
    fn get_audio_backend() -> LinuxAudioBackend {
        #[cfg(target_os = "linux")]
        return crate::APP_CONFIG.audio_backend;
        #[cfg(not(target_os = "linux"))]
        return LinuxAudioBackend::PipeWire;
    }

    #[inline(always)]
    fn get_input_audio_device() -> StrResult<AudioDevice> {
        AudioDevice::new(
            get_audio_backend(),
            AudioDeviceId::Default,
            AudioDeviceType::Input,
        )
    }

    #[inline(always)]
    pub fn get_input_sample_rate() -> StrResult<u32> {
        alvr_audio::get_sample_rate(&get_input_audio_device()?)
    }

    #[inline(always)]
    pub async fn record_audio_loop(sample_rate: u32, sender: &mut StreamSender<()>) -> StrResult {
        let device = get_input_audio_device()?;
        alvr_audio::record_audio_loop(device, 1, sample_rate, false, sender).await
    }

    #[inline(always)]
    pub async fn play_audio_loop(
        sample_rate: u32,
        config: AudioConfig,
        receiver: &mut StreamReceiver<()>,
    ) -> StrResult {
        let device = AudioDevice::new(
            get_audio_backend(),
            AudioDeviceId::Default,
            AudioDeviceType::Output,
        )?;
        alvr_audio::play_audio_loop(device, 2, sample_rate, config, receiver).await
    }
}
#[cfg(not(target_os = "android"))]
pub use non_android::*;
