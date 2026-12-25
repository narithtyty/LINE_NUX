use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
#[cfg(not(test))]
use tracing::warn;

use crate::domain::{ChatMessage, MessageContent, NotificationSoundConfig, NotificationSoundPreset};

const SAMPLE_RATE: u32 = 44_100;
const WAV_HEADER_LEN: usize = 44;
pub const DEFAULT_SOUND_COOLDOWN: Duration = Duration::from_millis(900);
#[cfg(not(test))]
const SOUND_PLAYBACK_TIMEOUT: Duration = Duration::from_secs(5);

static SOUND_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const SYSTEM_SOUND_CANDIDATES: [&str; 4] = [
    "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
    "/usr/share/sounds/freedesktop/stereo/message.oga",
    "/usr/share/sounds/freedesktop/stereo/complete.oga",
    "/usr/share/sounds/freedesktop/stereo/bell.oga",
];

/// External audio player command specification tried sequentially on Linux desktops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundCommandSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// Synthesize a 44.1 kHz, 16-bit, mono PCM WAV notification chime in pure Rust.
pub fn synthesize_preset_wav(preset: NotificationSoundPreset) -> Vec<u8> {
    let samples = match preset {
        NotificationSoundPreset::LineChime | NotificationSoundPreset::System => {
            synthesize_line_chime()
        }
        NotificationSoundPreset::SoftPop => synthesize_soft_pop(),
        NotificationSoundPreset::ClassicBell => synthesize_classic_bell(),
    };
    encode_pcm16_mono_wav(&samples, SAMPLE_RATE)
}

fn raised_sine_attack(t: f64, attack_secs: f64) -> f64 {
    if t <= 0.0 {
        0.0
    } else if t < attack_secs {
        let frac = t / attack_secs;
        0.5 * (1.0 - (PI * frac).cos())
    } else {
        1.0
    }
}

fn apply_tail_fade(samples: &mut [f64], fade_secs: f64) {
    let fade_samples = ((fade_secs * SAMPLE_RATE as f64).round() as usize).min(samples.len());
    if fade_samples == 0 {
        return;
    }
    let start = samples.len() - fade_samples;
    for (idx, sample) in samples[start..].iter_mut().enumerate() {
        let remaining = (fade_samples - idx) as f64 / fade_samples as f64;
        *sample *= remaining;
    }
}

fn synthesize_line_chime() -> Vec<f64> {
    let total_secs = 0.38;
    let total_samples = (total_secs * SAMPLE_RATE as f64).round() as usize;
    let sr = SAMPLE_RATE as f64;
    let mut buf = vec![0.0_f64; total_samples];

    for (i, out) in buf.iter_mut().enumerate() {
        let t = i as f64 / sr;
        let mut sample = 0.0_f64;

        // Note 1 (starts at 0.000s, decays smoothly throughout buffer): E6 (1318.51 Hz) + 2nd/3rd harmonics
        let env1 = raised_sine_attack(t, 0.004) * (-t * 16.0).exp();
        let wave1 = (2.0 * PI * 1318.51 * t).sin()
            + 0.16 * (2.0 * PI * 2637.02 * t).sin()
            + 0.05 * (2.0 * PI * 3955.53 * t).sin();
        sample += wave1 * env1;

        // Note 2 (0.090s..0.380s): A6 (1760.00 Hz) + 2nd/3rd harmonics
        if t >= 0.090 {
            let t2 = t - 0.090;
            let env = raised_sine_attack(t2, 0.004) * (-t2 * 10.0).exp();
            let wave = (2.0 * PI * 1760.00 * t2).sin()
                + 0.14 * (2.0 * PI * 3520.00 * t2).sin()
                + 0.04 * (2.0 * PI * 5280.00 * t2).sin();
            sample += wave * env;
        }

        *out = sample;
    }

    apply_tail_fade(&mut buf, 0.015);
    buf
}

fn synthesize_soft_pop() -> Vec<f64> {
    let total_secs = 0.18;
    let total_samples = (total_secs * SAMPLE_RATE as f64).round() as usize;
    let sr = SAMPLE_RATE as f64;
    let mut buf = vec![0.0_f64; total_samples];
    let mut phase = 0.0_f64;

    for (i, out) in buf.iter_mut().enumerate() {
        let t = i as f64 / sr;
        let freq = if t < 0.065 {
            540.0 + (920.0 - 540.0) * (t / 0.065)
        } else {
            920.0
        };
        phase += 2.0 * PI * freq / sr;
        let env = raised_sine_attack(t, 0.003) * (-t * 24.0).exp();
        let wave = phase.sin() + 0.12 * (2.0 * phase).sin();
        *out = wave * env;
    }

    apply_tail_fade(&mut buf, 0.010);
    buf
}

fn synthesize_classic_bell() -> Vec<f64> {
    let total_secs = 0.42;
    let total_samples = (total_secs * SAMPLE_RATE as f64).round() as usize;
    let sr = SAMPLE_RATE as f64;
    let mut buf = vec![0.0_f64; total_samples];

    for (i, out) in buf.iter_mut().enumerate() {
        let t = i as f64 / sr;
        let env = raised_sine_attack(t, 0.003) * (-t * 8.5).exp();
        let wave = (2.0 * PI * 1046.50 * t).sin()
            + 0.24 * (2.0 * PI * 2093.00 * t).sin()
            + 0.08 * (2.0 * PI * 3139.50 * t).sin();
        *out = wave * env;
    }

    apply_tail_fade(&mut buf, 0.015);
    buf
}

fn encode_pcm16_mono_wav(samples: &[f64], sample_rate: u32) -> Vec<u8> {
    let peak = samples
        .iter()
        .fold(0.0_f64, |acc, &s| acc.max(s.abs()));
    let scale = if peak > 1e-9 {
        (0.78 * i16::MAX as f64) / peak
    } else {
        0.0
    };

    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * 2;
    let block_align: u16 = 2;
    let bits_per_sample: u16 = 16;

    let mut out = Vec::with_capacity(WAV_HEADER_LEN + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM audio format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for &s in samples {
        let clamped = (s * scale).round().clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }

    out
}

/// Ensure a synthesized notification WAV file exists under `<cache_dir>/sounds/`,
/// creating it atomically if absent or truncated.
pub fn ensure_preset_wav_file(cache_dir: &Path, preset: NotificationSoundPreset) -> Result<PathBuf> {
    let sounds_dir = cache_dir.join("sounds");
    std::fs::create_dir_all(&sounds_dir).with_context(|| {
        format!(
            "failed to create notification sounds dir {}",
            sounds_dir.display()
        )
    })?;

    let slug = preset.cache_slug();
    let target = sounds_dir.join(format!("notif_{slug}_v1.wav"));
    if std::fs::metadata(&target)
        .map(|m| m.is_file() && m.len() > WAV_HEADER_LEN as u64)
        .unwrap_or(false)
    {
        return Ok(target);
    }

    let wav_bytes = synthesize_preset_wav(preset);
    let seq = SOUND_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = sounds_dir.join(format!(".notif_{slug}_v1.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, &wav_bytes)
        .with_context(|| format!("failed to write temp notification sound {}", tmp.display()))?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| {
            format!(
                "failed to rename notification sound {} to {}",
                tmp.display(),
                target.display()
            )
        });
    }
    Ok(target)
}

/// Locate a standard FreeDesktop notification sound file on the Linux host if installed.
pub fn find_system_notification_sound() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        SYSTEM_SOUND_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Build the ordered list of desktop audio playback commands for `file_path`.
pub fn build_playback_candidates(
    file_path: &Path,
    is_system_preset: bool,
    volume: f32,
) -> Vec<SoundCommandSpec> {
    let vol = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.8
    };
    let path_str = file_path.to_string_lossy().into_owned();

    #[cfg(target_os = "macos")]
    {
        let _ = is_system_preset;
        vec![SoundCommandSpec {
            program: "afplay".to_string(),
            args: vec!["-v".to_string(), format!("{vol:.3}"), path_str],
        }]
    }

    #[cfg(target_os = "linux")]
    {
        let pa_vol = (vol * 65_536.0).round() as u32;
        let mut specs = Vec::with_capacity(4);
        specs.push(SoundCommandSpec {
            program: "pw-play".to_string(),
            args: vec![
                "--media-role".to_string(),
                "Notification".to_string(),
                "--volume".to_string(),
                format!("{vol:.3}"),
                path_str.clone(),
            ],
        });
        specs.push(SoundCommandSpec {
            program: "paplay".to_string(),
            args: vec![
                "--client-name=LINE_NUX".to_string(),
                "--stream-name=Notification".to_string(),
                format!("--volume={pa_vol}"),
                path_str.clone(),
            ],
        });
        if is_system_preset {
            specs.push(SoundCommandSpec {
                program: "canberra-gtk-play".to_string(),
                args: vec![
                    "-i".to_string(),
                    "message-new-instant".to_string(),
                    "-d".to_string(),
                    "LINE_NUX".to_string(),
                ],
            });
        }
        if file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        {
            specs.push(SoundCommandSpec {
                program: "aplay".to_string(),
                args: vec!["-q".to_string(), path_str],
            });
        }
        specs
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (file_path, is_system_preset);
        Vec::new()
    }
}

/// Determine whether an incoming message should trigger a notification chime.
pub fn should_play_for_incoming(
    config: &NotificationSoundConfig,
    msg: &ChatMessage,
    active_chat_mid: Option<&str>,
    existed_before: bool,
    chat_muted: bool,
) -> bool {
    config.enabled
        && config.clamped_volume() > 0.001
        && !chat_muted
        && !msg.is_outgoing
        && !msg.is_unsent
        && !existed_before
        && !matches!(msg.content, MessageContent::ChatEvent { .. })
        && !(config.mute_active_chat && active_chat_mid == Some(msg.chat_mid.as_str()))
}

/// Non-blocking desktop notification sound player with burst cooldown protection.
pub struct NotificationSoundPlayer {
    cache_dir: PathBuf,
    cooldown: Duration,
    last_played_at: StdMutex<Option<Instant>>,
    playing: Arc<AtomicBool>,
}

impl NotificationSoundPlayer {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self::with_cooldown(cache_dir, DEFAULT_SOUND_COOLDOWN)
    }

    pub fn with_cooldown(cache_dir: PathBuf, cooldown: Duration) -> Self {
        Self {
            cache_dir,
            cooldown,
            last_played_at: StdMutex::new(None),
            playing: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Check and record the playback cooldown timestamp. Returns `true` if allowed to play.
    pub fn try_acquire_cooldown(&self, now: Instant) -> bool {
        let mut guard = match self.last_played_at.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(prev) = *guard {
            if now.saturating_duration_since(prev) < self.cooldown {
                return false;
            }
        }
        *guard = Some(now);
        true
    }

    /// Play a notification sound for an incoming LINE message if policy and cooldown allow.
    pub fn play_incoming(
        &self,
        config: &NotificationSoundConfig,
        msg: &ChatMessage,
        active_chat_mid: Option<&str>,
        existed_before: bool,
        chat_muted: bool,
    ) {
        if !should_play_for_incoming(config, msg, active_chat_mid, existed_before, chat_muted) {
            return;
        }
        if !self.try_acquire_cooldown(Instant::now()) {
            return;
        }
        self.play_now(config.preset, config.clamped_volume());
    }

    /// Play a preview sound on demand (bypasses burst cooldown).
    pub fn play_test(&self, preset: NotificationSoundPreset, volume: f32) {
        let vol = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.8
        };
        if vol > 0.001 {
            self.play_now(preset, vol);
        }
    }

    fn play_now(&self, preset: NotificationSoundPreset, volume: f32) {
        if self
            .playing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let cache_dir = self.cache_dir.clone();
        let playing = Arc::clone(&self.playing);

        #[cfg(test)]
        {
            let _ = (preset, volume, cache_dir);
            playing.store(false, Ordering::Release);
        }

        #[cfg(not(test))]
        {
            use std::process::{Command, Stdio};

            std::thread::spawn(move || {
                struct PlayingGuard(Arc<AtomicBool>);
                impl Drop for PlayingGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = PlayingGuard(playing);

                let (sound_path, is_system_preset) = match preset {
                    NotificationSoundPreset::System => {
                        if let Some(sys_path) = find_system_notification_sound() {
                            (sys_path, true)
                        } else {
                            match ensure_preset_wav_file(
                                &cache_dir,
                                NotificationSoundPreset::LineChime,
                            ) {
                                Ok(path) => (path, true),
                                Err(err) => {
                                    warn!("Failed to prepare fallback notification WAV: {err:#}");
                                    return;
                                }
                            }
                        }
                    }
                    other => match ensure_preset_wav_file(&cache_dir, other) {
                        Ok(path) => (path, false),
                        Err(err) => {
                            warn!("Failed to prepare notification WAV for {other:?}: {err:#}");
                            return;
                        }
                    },
                };

                let candidates = build_playback_candidates(&sound_path, is_system_preset, volume);
                let mut played = false;
                for spec in &candidates {
                    let mut child = match Command::new(&spec.program)
                        .args(&spec.args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                    {
                        Ok(c) => c,
                        Err(err) => {
                            tracing::debug!(
                                program = %spec.program,
                                error = %err,
                                "Notification audio command unavailable"
                            );
                            continue;
                        }
                    };

                    let deadline = Instant::now() + SOUND_PLAYBACK_TIMEOUT;
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) => {
                                if status.success() {
                                    played = true;
                                } else {
                                    tracing::debug!(
                                        program = %spec.program,
                                        code = ?status.code(),
                                        "Notification audio command exited non-zero"
                                    );
                                }
                                break;
                            }
                            Ok(None) => {
                                if Instant::now() >= deadline {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    tracing::debug!(
                                        program = %spec.program,
                                        "Notification audio command timed out"
                                    );
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            Err(err) => {
                                let _ = child.kill();
                                let _ = child.wait();
                                tracing::debug!(
                                    program = %spec.program,
                                    error = %err,
                                    "Failed to poll notification audio command"
                                );
                                break;
                            }
                        }
                    }
                    if played {
                        break;
                    }
                }
                if !played {
                    warn!("Unable to play notification sound with any desktop audio player");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_incoming_msg(is_outgoing: bool, content: MessageContent) -> ChatMessage {
        ChatMessage {
            id: "m_1".to_string(),
            chat_mid: "u_mint".to_string(),
            sender_mid: "u_mint".to_string(),
            sender_name: Some("มิ้นท์".to_string()),
            is_outgoing,
            content,
            created_at: 1_700_000_000_000,
            is_e2ee: false,
            reply_to_message_id: None,
            is_unsent: false,
            reactions: Vec::new(),
        }
    }

    #[test]
    fn synthesize_preset_wav_produces_valid_pcm_wav_for_all_presets() {
        for preset in NotificationSoundPreset::ALL {
            let wav = synthesize_preset_wav(preset);
            assert!(wav.len() > WAV_HEADER_LEN, "preset {preset:?} WAV too short");
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            assert_eq!(&wav[12..16], b"fmt ");
            assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
            assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
            assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
            assert_eq!(
                u32::from_le_bytes(wav[24..28].try_into().unwrap()),
                SAMPLE_RATE
            );
            assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16); // 16-bit
            assert_eq!(&wav[36..40], b"data");

            let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
            assert_eq!(wav.len(), WAV_HEADER_LEN + data_len);
            assert_eq!(data_len % 2, 0);

            let riff_len = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize;
            assert_eq!(riff_len, wav.len() - 8);

            // Verify non-silent audio normalized to roughly 0.78 of i16::MAX without clipping.
            let pcm_chunks = wav[WAV_HEADER_LEN..].as_chunks::<2>().0;
            let max_abs = pcm_chunks
                .iter()
                .map(|c| i16::from_le_bytes(*c).unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(
                max_abs > 20_000 && max_abs <= 26_500,
                "preset {preset:?} peak amplitude {max_abs} out of expected balanced range"
            );

            // Verify clean click-free fade-out at the end of the buffer.
            let last_sample = i16::from_le_bytes(*pcm_chunks.last().unwrap());
            assert!(
                last_sample.unsigned_abs() <= 32,
                "preset {preset:?} last sample {last_sample} did not fade cleanly to zero"
            );
        }
    }

    #[test]
    fn ensure_preset_wav_file_writes_and_reuses_cached_wav() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path1 = ensure_preset_wav_file(tmp.path(), NotificationSoundPreset::LineChime)?;
        assert!(path1.is_file());
        assert_eq!(
            path1,
            tmp.path().join("sounds").join("notif_line_chime_v1.wav")
        );
        let bytes1 = std::fs::read(&path1)?;
        assert!(bytes1.len() > WAV_HEADER_LEN);
        assert_eq!(&bytes1[0..4], b"RIFF");

        // Overwrite with a distinct valid-length sentinel to prove cached file is reused directly.
        let sentinel = vec![42u8; WAV_HEADER_LEN + 16];
        std::fs::write(&path1, &sentinel)?;
        let path2 = ensure_preset_wav_file(tmp.path(), NotificationSoundPreset::LineChime)?;
        assert_eq!(path2, path1);
        assert_eq!(std::fs::read(&path2)?, sentinel);

        // SoftPop and ClassicBell write their own distinct files.
        let pop_path = ensure_preset_wav_file(tmp.path(), NotificationSoundPreset::SoftPop)?;
        let bell_path = ensure_preset_wav_file(tmp.path(), NotificationSoundPreset::ClassicBell)?;
        assert_eq!(
            pop_path.file_name().and_then(|s| s.to_str()),
            Some("notif_soft_pop_v1.wav")
        );
        assert_eq!(
            bell_path.file_name().and_then(|s| s.to_str()),
            Some("notif_classic_bell_v1.wav")
        );
        Ok(())
    }

    #[test]
    fn should_play_for_incoming_filters_outgoing_duplicates_events_and_active_chat() {
        let cfg = NotificationSoundConfig::default();
        let incoming = sample_incoming_msg(false, MessageContent::Text("สวัสดี".to_string()));
        let outgoing = sample_incoming_msg(true, MessageContent::Text("ตอบกลับ".to_string()));
        let chat_event = sample_incoming_msg(
            false,
            MessageContent::ChatEvent {
                summary: "เข้าร่วมกลุ่ม".to_string(),
            },
        );

        // Normal incoming message plays both when active and inactive by default.
        assert!(should_play_for_incoming(&cfg, &incoming, None, false, false));
        assert!(should_play_for_incoming(
            &cfg,
            &incoming,
            Some("u_mint"),
            false,
            false
        ));

        // Muted chat suppresses sound completely.
        assert!(!should_play_for_incoming(&cfg, &incoming, None, false, true));

        // Outgoing, duplicate/redelivered, and ChatEvent are suppressed.
        assert!(!should_play_for_incoming(&cfg, &outgoing, None, false, false));
        assert!(!should_play_for_incoming(&cfg, &incoming, None, true, false));
        assert!(!should_play_for_incoming(&cfg, &chat_event, None, false, false));

        // Disabled or muted volume suppresses playback.
        let disabled = NotificationSoundConfig {
            enabled: false,
            ..cfg
        };
        assert!(!should_play_for_incoming(
            &disabled, &incoming, None, false, false
        ));

        let silent = NotificationSoundConfig { volume: 0.0, ..cfg };
        assert!(!should_play_for_incoming(
            &silent, &incoming, None, false, false
        ));

        // mute_active_chat mutes only the currently active chat.
        let mute_active = NotificationSoundConfig {
            mute_active_chat: true,
            ..cfg
        };
        assert!(!should_play_for_incoming(
            &mute_active,
            &incoming,
            Some("u_mint"),
            false,
            false
        ));
        assert!(should_play_for_incoming(
            &mute_active,
            &incoming,
            Some("u_other"),
            false,
            false
        ));
        assert!(should_play_for_incoming(
            &mute_active,
            &incoming,
            None,
            false,
            false
        ));
    }

    #[test]
    fn cooldown_suppresses_burst_and_allows_after_interval() {
        let tmp = tempfile::tempdir().unwrap();
        let player = NotificationSoundPlayer::with_cooldown(
            tmp.path().to_path_buf(),
            Duration::from_millis(900),
        );
        let t0 = Instant::now();
        assert!(player.try_acquire_cooldown(t0));
        assert!(!player.try_acquire_cooldown(t0 + Duration::from_millis(200)));
        assert!(!player.try_acquire_cooldown(t0 + Duration::from_millis(899)));
        assert!(player.try_acquire_cooldown(t0 + Duration::from_millis(900)));
        assert!(!player.try_acquire_cooldown(t0 + Duration::from_millis(1200)));
        assert!(player.try_acquire_cooldown(t0 + Duration::from_millis(1800)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_playback_candidates_formats_volume_and_fallbacks() {
        let wav_path = Path::new("/tmp/notif_line_chime_v1.wav");
        let wav_specs = build_playback_candidates(wav_path, false, 0.5);
        assert_eq!(wav_specs.len(), 3);
        assert_eq!(wav_specs[0].program, "pw-play");
        assert_eq!(
            wav_specs[0].args,
            vec![
                "--media-role",
                "Notification",
                "--volume",
                "0.500",
                "/tmp/notif_line_chime_v1.wav",
            ]
        );
        assert_eq!(wav_specs[1].program, "paplay");
        assert_eq!(
            wav_specs[1].args,
            vec![
                "--client-name=LINE_NUX",
                "--stream-name=Notification",
                "--volume=32768",
                "/tmp/notif_line_chime_v1.wav",
            ]
        );
        assert_eq!(wav_specs[2].program, "aplay");
        assert_eq!(wav_specs[2].args, vec!["-q", "/tmp/notif_line_chime_v1.wav"]);

        // System OGA file includes canberra-gtk-play and omits aplay.
        let oga_path = Path::new("/usr/share/sounds/freedesktop/stereo/message-new-instant.oga");
        let sys_specs = build_playback_candidates(oga_path, true, 1.5);
        assert_eq!(sys_specs.len(), 3);
        assert_eq!(sys_specs[0].program, "pw-play");
        assert_eq!(sys_specs[0].args[3], "1.000");
        assert_eq!(sys_specs[1].program, "paplay");
        assert_eq!(sys_specs[1].args[2], "--volume=65536");
        assert_eq!(sys_specs[2].program, "canberra-gtk-play");
        assert_eq!(
            sys_specs[2].args,
            vec!["-i", "message-new-instant", "-d", "LINE_NUX"]
        );

        // NaN volume falls back cleanly to 0.8.
        let nan_specs = build_playback_candidates(wav_path, true, f32::NAN);
        assert_eq!(nan_specs.len(), 4);
        assert_eq!(nan_specs[0].args[3], "0.800");
        assert_eq!(nan_specs[1].args[2], "--volume=52429");
        assert_eq!(nan_specs[2].program, "canberra-gtk-play");
        assert_eq!(nan_specs[3].program, "aplay");
    }
}
