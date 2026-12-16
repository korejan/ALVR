#![cfg(target_os = "linux")]

use alvr_audio::{AudioDevice, AudioDeviceType, get_devices_list};
use alvr_session::{AudioDeviceId, LinuxAudioBackend::Alsa};
use std::{env, fs, path::Path, process};

#[test]
fn a_broken_alsa_configuration_is_an_error_until_it_is_repaired() {
    // Its own file, as another run of this test may use the same directory.
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("asound-{}.conf", process::id()));
    // Safety: this is the only test of this program, so nothing else uses the environment.
    unsafe { env::set_var("ALSA_CONFIG_PATH", &path) };
    let open = || AudioDevice::new(Alsa, AudioDeviceId::Default, AudioDeviceType::Output);

    fs::write(&path, "pcm.default {").unwrap();
    assert!(open().is_err());
    assert!(get_devices_list(Alsa).is_err());

    fs::write(&path, "pcm.default { type null }").unwrap();
    assert!(open().is_ok());
    assert!(get_devices_list(Alsa).is_ok());

    fs::remove_file(&path).unwrap();
}
