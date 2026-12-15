use super::{json, parse, Projection, Row};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use telex::model::{Attention, Disposition};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuleKey {
    Tier(Attention),
    Kind(String),
}

impl RuleKey {
    fn validate(&self) -> Result<()> {
        if let Self::Kind(k) = self {
            ensure!(
                !k.is_empty()
                    && k.len() <= 128
                    && k.trim() == k
                    && !k.chars().any(char::is_control),
                "Use an exact message kind (1-128 bytes, no control characters)"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Sound {
    Silent,
    Default,
    Im,
    Mail,
    Reminder,
    Sms,
    Wave,
}

impl Sound {
    pub fn event(self) -> Option<&'static str> {
        match self {
            Self::Silent | Self::Wave => None,
            Self::Default => Some("Notification.Default"),
            Self::Im => Some("Notification.IM"),
            Self::Mail => Some("Notification.Mail"),
            Self::Reminder => Some("Notification.Reminder"),
            Self::Sms => Some("Notification.SMS"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AlertRule {
    pub key: RuleKey,
    pub popup: bool,
    pub sound: Sound,
    pub wave_name: Option<String>,
}

impl AlertRule {
    fn standard(key: RuleKey) -> Self {
        let sound = match key {
            RuleKey::Tier(Attention::Interrupt) => Sound::Reminder,
            RuleKey::Tier(Attention::NextCheckpoint) => Sound::Im,
            RuleKey::Tier(Attention::Fyi) => Sound::Mail,
            _ => Sound::Default,
        };
        Self {
            key,
            popup: true,
            sound,
            wave_name: None,
        }
    }
    pub fn enabled(&self) -> bool {
        self.popup || self.sound != Sound::Silent
    }
}

#[derive(Serialize)]
pub struct AlertSettings {
    pub configured: bool,
    pub enabled: bool,
    pub rules: Vec<AlertRule>,
}
pub struct Notice {
    pub row: Row,
    pub rule: AlertRule,
}

impl Projection {
    fn saved_rule(&self, key: &RuleKey) -> Result<Option<AlertRule>> {
        let row: Option<(bool, String, Option<String>)> = self
            .db
            .query_row(
                "SELECT popup,sound,wave_name FROM alert_rules WHERE key=?1",
                [json(key)?],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(popup, sound, wave_name)| {
            Ok(AlertRule {
                key: key.clone(),
                popup,
                sound: parse(sound)?,
                wave_name,
            })
        })
        .transpose()
    }
    pub fn alert_rule(&self, key: RuleKey) -> Result<AlertRule> {
        key.validate()?;
        Ok(self
            .saved_rule(&key)?
            .unwrap_or_else(|| AlertRule::standard(key)))
    }
    pub fn alerts_enabled(&self) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT enabled FROM alert_master WHERE id=1", [], |r| {
                r.get(0)
            })?)
    }
    pub fn set_alerts_enabled(&self, enabled: bool) -> Result<()> {
        self.db
            .execute("UPDATE alert_master SET enabled=?1 WHERE id=1", [enabled])?;
        Ok(())
    }

    pub fn alert_settings(&self, configured: bool) -> Result<AlertSettings> {
        let mut rules = Vec::new();
        for tier in [
            Attention::Interrupt,
            Attention::NextCheckpoint,
            Attention::Background,
            Attention::Fyi,
        ] {
            rules.push(self.alert_rule(RuleKey::Tier(tier))?);
        }
        let mut q = self
            .db
            .prepare("SELECT key,popup,sound,wave_name FROM alert_rules ORDER BY key")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let key = parse(r.get(0)?)?;
            if matches!(key, RuleKey::Kind(_)) {
                rules.push(AlertRule {
                    key,
                    popup: r.get(1)?,
                    sound: parse(r.get(2)?)?,
                    wave_name: r.get(3)?,
                });
            }
        }
        Ok(AlertSettings {
            configured,
            enabled: self.alerts_enabled()?,
            rules,
        })
    }
    pub fn save_alert(&self, key: RuleKey, popup: bool, sound: Sound) -> Result<()> {
        key.validate()?;
        if sound == Sound::Wave {
            ensure!(
                self.saved_rule(&key)?.and_then(|r| r.wave_name).is_some(),
                "Choose a WAV file for this rule first"
            );
        }
        self.db.execute("INSERT INTO alert_rules(key,popup,sound) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET popup=excluded.popup,sound=excluded.sound",params![json(&key)?,popup,json(&sound)?])?;
        Ok(())
    }
    pub fn remove_alert_override(&self, kind: String) -> Result<()> {
        ensure!(
            self.db.execute(
                "DELETE FROM alert_rules WHERE key=?1",
                [json(&RuleKey::Kind(kind))?]
            )? == 1,
            "Unknown kind override"
        );
        Ok(())
    }
    pub fn import_wave(&self, key: RuleKey, name: String, bytes: Vec<u8>) -> Result<()> {
        key.validate()?;
        ensure!(
            name.len() <= 255
                && !name.contains(['\\', '/'])
                && !name.chars().any(char::is_control)
                && name.to_ascii_lowercase().ends_with(".wav"),
            "Choose a .wav file"
        );
        let pcm = canonical_wave(&bytes)?;
        let popup = self.alert_rule(key.clone())?.popup;
        self.db.execute("INSERT INTO alert_rules(key,popup,sound,wave_name,wave) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(key) DO UPDATE SET sound=excluded.sound,wave_name=excluded.wave_name,wave=excluded.wave",
            params![json(&key)?,popup,json(&Sound::Wave)?,name,pcm])?;
        Ok(())
    }
    pub fn wave(&self, key: &RuleKey) -> Result<Vec<u8>> {
        let bytes: Vec<u8> = self
            .db
            .query_row(
                "SELECT wave FROM alert_rules WHERE key=?1 AND wave IS NOT NULL",
                [json(key)?],
                |r| r.get(0),
            )
            .context("Custom WAV unavailable")?;
        canonical_wave(&bytes)
    }
    pub(super) fn delivery_alert(&self, row: &Row) -> Result<Option<AlertRule>> {
        if row.role != "to"
            || row.to != row.key.recipient
            || row
                .disposition
                .as_deref()
                .is_some_and(Disposition::is_terminal_str)
        {
            return Ok(None);
        }
        if let Some(rule) = self.saved_rule(&RuleKey::Kind(row.kind.clone()))? {
            return Ok(Some(rule));
        }
        Ok(match row.attention.as_str() {
            "interrupt" | "next-checkpoint" | "background" | "fyi" => {
                Some(self.alert_rule(RuleKey::Tier(Attention::parse(&row.attention)?))?)
            }
            _ => None,
        })
    }
}

pub const MAX_WAVE: usize = 2 * 1024 * 1024;
/// Import bounded PCM samples, not a path or arbitrary RIFF data for the native decoder.
fn canonical_wave(bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (44..=MAX_WAVE).contains(&bytes.len()),
        "WAV must be at most 2 MiB and contain audio"
    );
    let u16le = |v: &[u8]| u16::from_le_bytes([v[0], v[1]]);
    let u32le = |v: &[u8]| u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
    ensure!(
        &bytes[..4] == b"RIFF"
            && &bytes[8..12] == b"WAVE"
            && u32le(&bytes[4..8]) as usize == bytes.len() - 8,
        "Invalid RIFF/WAVE length or signature"
    );
    let (mut fmt, mut data) = (None, None);
    let mut pos = 12;
    while pos < bytes.len() {
        let head = bytes.get(pos..pos + 8).context("Truncated WAV chunk")?;
        let size = u32le(&head[4..]) as usize;
        pos += 8;
        ensure!(size <= bytes.len() - pos, "Truncated WAV data");
        let chunk = &bytes[pos..pos + size];
        match &head[..4] {
            b"fmt " => {
                ensure!(fmt.is_none() && size >= 16, "Invalid WAV format chunk");
                fmt = Some(&chunk[..16])
            }
            b"data" => {
                ensure!(data.is_none(), "Multiple WAV data chunks");
                data = Some(chunk)
            }
            _ => {}
        }
        pos += size + (size % 2);
        ensure!(pos <= bytes.len(), "Truncated WAV padding");
    }
    let fmt = fmt.context("Missing WAV format")?;
    let data = data.context("Missing WAV samples")?;
    let (channels, rate, align, bits) = (
        u16le(&fmt[2..]),
        u32le(&fmt[4..]),
        u16le(&fmt[12..]),
        u16le(&fmt[14..]),
    );
    ensure!(
        u16le(fmt) == 1
            && (1..=2).contains(&channels)
            && (8000..=96000).contains(&rate)
            && matches!(bits, 8 | 16),
        "Use uncompressed 8- or 16-bit PCM, mono/stereo, 8-96 kHz"
    );
    let stride = channels * bits / 8;
    ensure!(
        align == stride && u32le(&fmt[8..]) == rate * u32::from(stride),
        "Invalid PCM sample alignment"
    );
    if data.is_empty()
        || !data.len().is_multiple_of(usize::from(stride))
        || data.len() > 10 * rate as usize * usize::from(stride)
    {
        bail!("Choose a nonempty WAV no longer than 10 seconds");
    }
    let padded = data.len() + data.len() % 2;
    let mut out = Vec::with_capacity(44 + padded);
    out.extend(b"RIFF");
    out.extend(((36 + padded) as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(fmt);
    out.extend(b"data");
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    out.resize(44 + padded, 0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn clip(samples: usize) -> Vec<u8> {
        let padded = samples + samples % 2;
        let mut b = Vec::new();
        b.extend(b"RIFF");
        b.extend(((36 + padded) as u32).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(8000u32.to_le_bytes());
        b.extend(8000u32.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(8u16.to_le_bytes());
        b.extend(b"data");
        b.extend((samples as u32).to_le_bytes());
        b.resize(44 + padded, 128);
        b
    }

    #[test]
    fn imported_pcm_is_bounded_and_discards_ancillary_chunks() {
        let normal = clip(160);
        let mut extra = normal.clone();
        extra.splice(36..36, b"JUNK\x04\x00\x00\x00abcd".iter().copied());
        let len = (extra.len() - 8) as u32;
        extra[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(canonical_wave(&extra).unwrap(), normal);
        let mut bad = normal.clone();
        bad[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(canonical_wave(&bad).is_err());
        let mut wrong_rate = normal;
        wrong_rate[28] = 0;
        assert!(canonical_wave(&wrong_rate).is_err());
        assert!(canonical_wave(&clip(80001)).is_err());
    }
}
