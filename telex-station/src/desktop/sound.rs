use anyhow::{bail, Context, Result};
use telex_station::projection::alerts::Sound;
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Media::Audio::{
            PlaySoundW, SND_ALIAS, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_NOSTOP, SND_SYSTEM,
        },
        UI::Shell::{SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS},
    },
    UI::Notifications::{ToastNotificationManager, ToastNotificationMode},
};

/// WinMM requires the memory for asynchronous WAV playback to outlive the call.
/// Only this owner starts direct audio in Station; a successful next request
/// replaces the previous sound, and shutdown explicitly stops playback first.
#[derive(Default)]
pub(super) struct Player {
    active_wave: Option<Vec<u8>>,
}

impl Player {
    pub fn request(
        &mut self,
        aumid: &str,
        sound: Sound,
        wave: Option<Vec<u8>>,
        preview: bool,
    ) -> Result<()> {
        check_sound_settings(aumid)?;
        let mode = ToastNotificationManager::GetDefault()?
            .NotificationMode()
            .context("Windows Do Not Disturb state unavailable; no separate audio requested")?;
        if mode != ToastNotificationMode::Unrestricted {
            bail!("sound suppressed by Windows notification mode ({})", mode.0);
        }
        let posture = unsafe { SHQueryUserNotificationState() }?;
        if posture != QUNS_ACCEPTS_NOTIFICATIONS {
            bail!(
                "sound suppressed by Windows desktop posture ({})",
                posture.0
            );
        }
        self.play(sound, wave, preview)
    }

    fn play(&mut self, sound: Sound, wave: Option<Vec<u8>>, preview: bool) -> Result<()> {
        let mut flags = SND_ASYNC | SND_NODEFAULT | SND_SYSTEM;
        if !preview {
            flags |= SND_NOSTOP;
        }
        let alias;
        let source = if sound == Sound::Wave {
            let bytes = wave.as_deref().context("missing imported WAV")?;
            flags |= SND_MEMORY;
            PCWSTR(bytes.as_ptr().cast())
        } else {
            alias = HSTRING::from(sound.event().context("no sound selected")?);
            flags |= SND_ALIAS;
            PCWSTR(alias.as_ptr())
        };
        if !unsafe { PlaySoundW(source, None, flags) }.as_bool() {
            bail!("Windows declined playback (sound busy, unavailable or disabled)");
        }
        self.active_wave = wave;
        Ok(())
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        if self.active_wave.is_some() {
            unsafe {
                let _ = PlaySoundW(PCWSTR::null(), None, Default::default());
            }
        }
    }
}

pub(super) fn check_sound_settings(aumid: &str) -> Result<()> {
    use std::io::ErrorKind;
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let settings = match RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings")
    {
        Ok(key) => key,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("cannot read Windows notification sound preferences"),
    };
    match settings.get_value::<u32, _>("NOC_GLOBAL_SETTING_ALLOW_NOTIFICATION_SOUND") {
        Ok(0) => bail!("Windows notification sounds are disabled"),
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(e).context("Windows sound preference unavailable")
        }
        _ => {}
    }
    let app = match settings.open_subkey(aumid) {
        Ok(key) => key,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("cannot read app sound preference"),
    };
    match app.get_value::<String, _>("SoundFile") {
        Ok(s) if s.is_empty() => bail!("Windows has muted notifications for Station"),
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).context("app sound preference unavailable")
        }
        _ => Ok(()),
    }
}

#[test]
#[ignore = "tests WinMM with 10ms of digital silence; does not change Windows settings"]
fn windows_accepts_silent_pcm() {
    let mut silent=b"RIFF\x74\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x50\0\0\0".to_vec();
    silent.resize(124, 0x80);
    let mut player = Player::default();
    player.play(Sound::Wave, Some(silent), false).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(40));
}
