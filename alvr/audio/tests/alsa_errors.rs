#![cfg(target_os = "linux")]

use alvr_audio::{AudioDevice, AudioDeviceType, get_sample_rate};
use alvr_session::{AudioDeviceId, LinuxAudioBackend::Alsa};
use std::{env, fs, path::Path, process};

// Two directions are tried. If the device only has one, only that one tells what is wrong.
#[test]
fn a_failure_tells_its_reason() {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("asound-err-{}.conf", process::id()));
    // Safety: this is the only test of this program, so nothing else uses the environment.
    unsafe { env::set_var("ALSA_CONFIG_PATH", &path) };

    let gone = cpal::ErrorKind::DeviceNotAvailable.to_string();
    for directions in [
        "playback.pcm gone",
        "capture.pcm gone",
        "playback.pcm gone capture.pcm gone",
    ] {
        // Most builds of ALSA refuse higher card numbers with another error.
        let config =
            format!("pcm.gone {{ type hw card 31 }} pcm.default {{ type asym {directions} }}");
        fs::write(&path, config).unwrap();
        for device_type in [AudioDeviceType::Output, AudioDeviceType::Input] {
            let device = AudioDevice::new(Alsa, AudioDeviceId::Default, device_type).unwrap();
            let error = get_sample_rate(&device).unwrap_err();
            assert_eq!(error.matches(&gone).count(), 1, "{directions}: {error}");
        }
    }

    fs::remove_file(&path).unwrap();
}
