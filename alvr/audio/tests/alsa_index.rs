#![cfg(target_os = "linux")]

use alvr_audio::{AudioDevice, AudioDeviceType::VirtualMicrophoneInput};
use alvr_session::{AudioDeviceId, LinuxAudioBackend::Alsa};
use std::{env, fs, path::Path, process};

// Without this ALSA fails to list any device on a computer with a sound card.
const SOUND_CARDS: &str =
    "ctl.hw { @args [ CARD ] @args.CARD { type integer } type hw card $CARD }";

// Another device can take the index of a removed one. A microphone must not go there.
#[test]
fn a_device_chosen_by_index_is_found_again_as_the_same_device() {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("asound-index-{}.conf", process::id()));
    // Safety: this is the only test of this program, so nothing else uses the environment.
    unsafe { env::set_var("ALSA_CONFIG_PATH", &path) };
    let connect = |names: &[&str]| {
        // Named like those of a sound card, which cpal's `device_by_id` does not find.
        let device = |name: &&str| {
            let id = name.replace(' ', "_");
            format!(
                "pcm.{id} {{ @args [ CARD ] @args.CARD {{ type string }}
                    type null hint {{ show on description \"{name}\" }} }}
                pcm.'{id}:CARD=Test' {{ type null }}\n"
            )
        };
        let devices = names.iter().map(device).collect::<String>();
        fs::write(&path, format!("{SOUND_CARDS}\n{devices}")).unwrap();
    };
    let new = |id| AudioDevice::new(Alsa, id, VirtualMicrophoneInput).unwrap();
    let first = AudioDeviceId::Index(1);

    connect(&["CABLE Input", "Speakers"]);
    let device = new(first.clone());
    let find_again = |id| {
        let device = device.find_again(Alsa, id, VirtualMicrophoneInput)?;
        device.name()
    };

    connect(&["Speakers", "VoiceMeeter Input"]);
    assert_eq!(new(first.clone()).name().unwrap(), "Speakers");
    assert!(find_again(first.clone()).is_err());
    assert_eq!(
        find_again(AudioDeviceId::Default).unwrap(),
        "VoiceMeeter Input"
    );

    connect(&["Speakers", "CABLE Input"]);
    assert_eq!(find_again(first).unwrap(), "CABLE Input");

    fs::remove_file(&path).unwrap();
}
