use super::show;
use super::sound::Player;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tauri::AppHandle;
use telex_station::projection::alerts::{AlertRule, Sound};
use windows::{
    core::HSTRING,
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{NotificationSetting, ToastNotification, ToastNotificationManager},
};

pub(super) const AUMID: &str = "com.lossyrob.telex.station";

fn identify(aumid: &str) -> Result<()> {
    unsafe {
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(aumid))
    }
    .context("setting Station notification identity")
}

fn text(value: &str, limit: usize) -> String {
    value.chars().filter(|c|!c.is_control() && !matches!(*c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(limit).collect::<String>().replace('&',"&amp;").replace('<',"&lt;").replace('>',"&gt;")
}

#[derive(Default)]
pub(super) struct Toasts {
    active: VecDeque<ToastNotification>,
    player: Player,
}
impl Toasts {
    pub fn alert(
        &mut self,
        rule: &AlertRule,
        wave: Option<Vec<u8>>,
        content: ToastText<'_>,
        app: AppHandle,
        nav: Arc<Mutex<Option<i64>>>,
        id: Option<i64>,
    ) -> Result<String> {
        self.deliver(
            AUMID,
            rule,
            wave,
            content,
            DeliveryMode {
                preview: id.is_none(),
                suppress_popup: false,
            },
            move || {
                if let Some(id) = id {
                    *nav.lock().unwrap() = Some(id);
                }
                if let Err(e) = show(&app) {
                    eprintln!("Notification navigation failed: {e:#}");
                }
            },
        )
    }

    fn deliver(
        &mut self,
        aumid: &str,
        rule: &AlertRule,
        wave: Option<Vec<u8>>,
        content: ToastText<'_>,
        mode: DeliveryMode,
        activate: impl Fn() + Send + 'static,
    ) -> Result<String> {
        if !rule.enabled() {
            return Ok("Feed only: sound and popup off".into());
        }
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{aumid}"))?;
        key.set_value("DisplayName", &"Telex Station")?;
        identify(aumid)?;
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid))
            .context("creating Windows notifier")?;
        // Windows may not know a new unpackaged AUMID's preference before its
        // first submission. Never interpret missing settings as Enabled.
        let setting = notifier.Setting();
        if let Ok(s) = &setting {
            if *s != NotificationSetting::Enabled {
                return Ok(format!("Suppressed by Windows (setting {})", s.0));
            }
        }
        let mut evidence = Vec::new();
        if rule.popup {
            let audio = match rule.sound.event() {
                Some(alias) => format!("<audio src=\"ms-winsoundevent:{alias}\"/>"),
                None => "<audio silent=\"true\"/>".to_string(),
            };
            self.post(&notifier, content, &audio, mode.suppress_popup, activate)?;
            evidence.push(format!(
                "Submitted to Windows; popup requested, toast sound: {}",
                rule.sound.event().unwrap_or("silent")
            ));
            if rule.sound.event().is_some() {
                if let Err(e) = super::sound::check_sound_settings(aumid) {
                    evidence.push(e.to_string());
                }
            }
        }
        if rule.sound == Sound::Wave || (!rule.popup && rule.sound != Sound::Silent) {
            // Standalone playback must never bypass a known OS block. Unlike
            // native toast audio, it also needs an explicit unrestricted mode.
            if setting.is_err() {
                evidence
                    .push("sound not requested: Windows app notification setting unknown".into());
            } else {
                match self.player.request(aumid, rule.sound, wave, mode.preview) {
                    Ok(()) => evidence.push(format!(
                        "{:?} sound requested through Windows system audio",
                        rule.sound
                    )),
                    Err(e) => evidence.push(format!("sound not played: {e:#}")),
                }
            }
        }
        if let Err(e) = setting {
            evidence.push(format!("OS setting unavailable: {e}"));
        }
        evidence.push("human receipt unknown".into());
        Ok(evidence.join("; "))
    }

    fn post(
        &mut self,
        notifier: &windows::UI::Notifications::ToastNotifier,
        content: ToastText<'_>,
        audio: &str,
        suppress_popup: bool,
        activate: impl Fn() + Send + 'static,
    ) -> Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(format!("<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text><text placement=\"attribution\">{}</text></binding></visual>{audio}</toast>",
            text(content.title,100),text(content.body,240),text(content.source,100))))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.SetSuppressPopup(suppress_popup)?;
        toast.Activated(&TypedEventHandler::new(move |_, _| {
            activate();
            Ok(())
        }))?;
        // Retire old notifications rather than leaving a clickable surface with
        // an expired in-process activation handler.
        if self.active.len() >= 64 {
            if let Some(old) = self.active.front() {
                notifier.Hide(old)?;
            }

            self.active.pop_front();
        }
        notifier.Show(&toast).context("submitting to Windows")?;
        self.active.push_back(toast);
        Ok(())
    }
}

pub(super) struct ToastText<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub source: &'a str,
}
struct DeliveryMode {
    preview: bool,
    suppress_popup: bool,
}

#[test]
#[ignore = "submits a silent synthetic notification under a unique disposable Windows app ID"]
fn windows_submission_without_banner() {
    let id = format!(
        "com.lossyrob.telex.fixture.{}",
        telex::application_client::RuntimeId::fresh().unwrap().0
    );
    let mut toasts = Toasts::default();
    let result = toasts.deliver(
        &id,
        &AlertRule {
            key: telex_station::projection::alerts::RuleKey::Kind("test".into()),
            popup: true,
            sound: Sound::Silent,
            wave_name: None,
        },
        None,
        ToastText {
            title: "Station fixture",
            body: "<b>inert</b>\u{202e}",
            source: "synthetic",
        },
        DeliveryMode {
            preview: true,
            suppress_popup: true,
        },
        || {},
    );
    let app_id = HSTRING::from(&id);
    if let Some(t) = toasts.active.front() {
        ToastNotificationManager::CreateToastNotifierWithId(&app_id)
            .unwrap()
            .Hide(t)
            .unwrap();
    }
    // Exercise the custom-WAV production path without making an audible
    // sound or posting a second banner. No OS suppression is overridden.
    let mut silent=b"RIFF\x74\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x50\0\0\0".to_vec();
    silent.resize(124, 0x80);
    let custom = toasts.deliver(
        &id,
        &AlertRule {
            key: telex_station::projection::alerts::RuleKey::Kind("test".into()),
            popup: false,
            sound: Sound::Wave,
            wave_name: Some("silent.wav".into()),
        },
        Some(silent),
        ToastText {
            title: "Silent audio probe",
            body: "",
            source: "fixture",
        },
        DeliveryMode {
            preview: true,
            suppress_popup: true,
        },
        || {},
    );
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    hkcu.delete_subkey(format!(r"Software\Classes\AppUserModelId\{id}"))
        .unwrap();
    assert!(
        result.unwrap().starts_with("Submitted to Windows"),
        "OS notifications disabled"
    );
    let custom = custom.unwrap();
    println!("Custom PCM test: {custom}");
    assert!(
        custom.contains("Wave sound requested")
            || custom.contains("suppressed by Windows")
            || custom.contains("Windows notification sounds are disabled")
            || custom.contains("Windows has muted notifications"),
        "{custom}"
    );
}
