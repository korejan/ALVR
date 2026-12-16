#![cfg(target_os = "linux")]

use alvr_audio::{AudioDevice, AudioDeviceType, get_sample_rate, record_audio_loop};
use alvr_session::{
    AudioDeviceId, LinuxAudioBackend::Alsa, SocketBufferSize as Buffer, SocketProtocol::Tcp,
};
use alvr_sockets::{AUDIO, StreamSocketBuilder};
use std::{
    env, fs,
    net::{IpAddr, Ipv4Addr},
    path::Path,
    process,
    time::Duration,
};
use tokio::time;

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

// The other side plays with the rate it was told, so sound with any other must not be sent.
#[tokio::test]
async fn only_the_agreed_sample_rate_is_recorded() {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("asound-rate-{}.conf", process::id()));
    // Safety: this is the only test of this program, so nothing else uses the environment.
    unsafe { env::set_var("ALSA_CONFIG_PATH", &path) };
    fs::write(&path, "pcm.default { type null }").unwrap();

    let listener = StreamSocketBuilder::listen_for_server(0, Tcp, Buffer::Default, Buffer::Default)
        .await
        .unwrap();
    let StreamSocketBuilder::Tcp(tcp_listener) = &listener else {
        unreachable!()
    };
    let port = tcp_listener.local_addr().unwrap().port();
    let (sending, receiving) = tokio::join!(
        StreamSocketBuilder::connect_to_client(
            LOCALHOST,
            port,
            0,
            Tcp,
            0,
            Buffer::Default,
            Buffer::Default
        ),
        listener.accept_from_server(LOCALHOST, 0)
    );
    let (sending, receiving) = (sending.unwrap(), receiving.unwrap());
    let mut sender = sending.request_stream(AUDIO).await.unwrap();
    let mut receiver = receiving.subscribe_to_stream::<()>(AUDIO).await.unwrap();
    tokio::spawn(async move { receiving.receive_loop().await });

    let device = AudioDevice::new(Alsa, AudioDeviceId::Default, AudioDeviceType::Input).unwrap();
    let rate = get_sample_rate(&device).unwrap();
    let other = rate + 100;
    let mut record = async |agreed_rate| {
        let recording = record_audio_loop(device.clone(), 1, agreed_rate, false, &mut sender);
        tokio::select! {
            result = recording => Err(result.unwrap_err()),
            packet = receiver.recv() => Ok(packet.unwrap().buffer.len()),
            () = time::sleep(Duration::from_secs(5)) => panic!("nothing recorded"),
        }
    };
    assert_eq!(
        record(other).await.unwrap_err(),
        format!("The sample rate is now {rate} Hz instead of {other} Hz")
    );
    assert!(record(rate).await.unwrap() > 0);

    fs::remove_file(&path).unwrap();
}
