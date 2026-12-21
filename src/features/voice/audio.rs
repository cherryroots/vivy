//! Turning ElevenLabs' audio into what a Discord voice message needs: an OGG Opus file,
//! its length, and a waveform (the bars Discord draws). ffmpeg does the decoding.

use std::time::Duration;

use anyhow::{Context as _, bail};
use tokio::process::Command;

/// How long ffmpeg may take for one clip.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The sample rate the waveform is measured at. Plenty for drawing bars.
const WAVE_RATE: u32 = 8000;
/// Discord draws at most 256 bars, about one per tenth of a second.
const MAX_BARS: usize = 256;
const BARS_PER_SECOND: f64 = 10.0;

/// A clip ready to send.
pub struct Clip {
    pub ogg: Vec<u8>,
    pub seconds: f64,
    /// One byte per bar, 0 to 255.
    pub waveform: Vec<u8>,
}

/// Re-encodes `audio` (any format ffmpeg reads) as mono OGG Opus and measures it.
pub async fn prepare(audio: &[u8]) -> anyhow::Result<Clip> {
    // A real file, like `util::frames`: some formats can't be read from a pipe.
    let dir = tempfile::tempdir().context("creating a temporary folder")?;
    let input = dir.path().join("input");
    let output = dir.path().join("voice.ogg");
    tokio::fs::write(&input, audio).await?;

    // Encode OGG Opus and decode 8 kHz s16le waveform samples in one ffmpeg invocation.
    let rate = WAVE_RATE.to_string();
    let raw = ffmpeg(&[
        "-i",
        path(&input)?,
        "-map",
        "0:a:0",
        "-ac",
        "1",
        "-ar",
        "48000",
        "-c:a",
        "libopus",
        "-b:a",
        "64k",
        "-f",
        "ogg",
        path(&output)?,
        "-map",
        "0:a:0",
        "-ac",
        "1",
        "-ar",
        &rate,
        "-f",
        "s16le",
        "pipe:1",
    ])
    .await?;
    let ogg = tokio::fs::read(&output).await?;

    let (pairs, _) = raw.as_chunks::<2>();
    let samples: Vec<i16> = pairs.iter().map(|&pair| i16::from_le_bytes(pair)).collect();
    if samples.is_empty() {
        bail!("the audio was empty");
    }
    let seconds = samples.len() as f64 / f64::from(WAVE_RATE);
    Ok(Clip {
        ogg,
        seconds,
        waveform: waveform(&samples, seconds),
    })
}

/// Measures the duration in seconds of `audio` (MP3, OGG, WAV, etc.) without re-encoding.
pub async fn duration_secs(audio: &[u8]) -> anyhow::Result<f64> {
    if let Some(secs) = parse_duration_in_memory(audio) {
        return Ok(secs);
    }

    let dir = tempfile::tempdir().context("creating a temporary folder")?;
    let input = dir.path().join("input");
    tokio::fs::write(&input, audio).await?;

    if let Some(secs) = ffprobe_duration(&input).await? {
        return Ok(secs);
    }

    let rate = WAVE_RATE.to_string();
    let raw = ffmpeg(&[
        "-i",
        path(&input)?,
        "-ac",
        "1",
        "-ar",
        &rate,
        "-f",
        "s16le",
        "-",
    ])
    .await?;
    let (pairs, _) = raw.as_chunks::<2>();
    if pairs.is_empty() {
        bail!("the audio was empty");
    }
    Ok(pairs.len() as f64 / f64::from(WAVE_RATE))
}

async fn ffprobe_duration(input: &std::path::Path) -> anyhow::Result<Option<f64>> {
    let mut command = Command::new("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(input)
        .kill_on_drop(true);
    let Ok(output) = tokio::time::timeout(TIMEOUT, command.output()).await else {
        bail!("ffprobe took too long");
    };
    let Ok(output) = output else {
        return Ok(None);
    };
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(secs) = text.trim().parse::<f64>() else {
        return Ok(None);
    };
    if secs.is_finite() && secs > 0.0 {
        Ok(Some(secs))
    } else {
        Ok(None)
    }
}

fn parse_duration_in_memory(audio: &[u8]) -> Option<f64> {
    parse_wav_duration(audio)
        .or_else(|| parse_ogg_duration(audio))
        .or_else(|| parse_mp3_duration(audio))
}

fn parse_wav_duration(audio: &[u8]) -> Option<f64> {
    if audio.len() < 12 || &audio[0..4] != b"RIFF" || &audio[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_bytes: Option<u32> = None;
    while pos + 8 <= audio.len() {
        let id = &audio[pos..pos + 4];
        let size = u32::from_le_bytes(audio[pos + 4..pos + 8].try_into().ok()?);
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size as usize);
        if id == b"fmt " && size >= 16 && payload_start + 16 <= audio.len() {
            let br = u32::from_le_bytes(
                audio[payload_start + 8..payload_start + 12]
                    .try_into()
                    .ok()?,
            );
            if br > 0 {
                byte_rate = Some(br);
            }
        } else if id == b"data" && size > 0 {
            // Note: streaming/piped WAV from `ffmpeg -f wav -` can have size 0xFFFFFFFF;
            // only trust `data` size when it fits inside the actual buffer.
            if payload_end <= audio.len() {
                data_bytes = Some(size);
            }
        }
        if let (Some(br), Some(db)) = (byte_rate, data_bytes) {
            return Some(f64::from(db) / f64::from(br));
        }
        let padded = (size as usize).saturating_add((size as usize) & 1);
        pos = payload_start.checked_add(padded)?;
    }
    None
}

fn parse_ogg_duration(audio: &[u8]) -> Option<f64> {
    if audio.len() < 28 || !audio.starts_with(b"OggS") {
        return None;
    }
    // Extract first page's packet to determine codec sample rate (and Opus pre-skip).
    let n_segs = audio[26] as usize;
    let header_end = 27 + n_segs;
    if header_end > audio.len() {
        return None;
    }
    let body_len: usize = audio[27..header_end].iter().map(|&b| b as usize).sum();
    let pkt_end = header_end.checked_add(body_len)?;
    if pkt_end > audio.len() {
        return None;
    }
    let pkt = &audio[header_end..pkt_end];
    let (sample_rate, pre_skip): (u32, i64) = if pkt.starts_with(b"OpusHead") && pkt.len() >= 12 {
        let skip = u16::from_le_bytes(pkt[10..12].try_into().ok()?);
        (48_000, i64::from(skip))
    } else if pkt.starts_with(b"\x01vorbis") && pkt.len() >= 16 {
        let sr = u32::from_le_bytes(pkt[12..16].try_into().ok()?);
        if sr == 0 {
            return None;
        }
        (sr, 0)
    } else {
        return None;
    };

    // Scan backwards from the end (up to 64 KiB) for the last valid OggS page.
    let search_start = audio.len().saturating_sub(65_536);
    let tail = &audio[search_start..];
    for rel in (0..=tail.len().saturating_sub(27)).rev() {
        if &tail[rel..rel + 4] != b"OggS" || tail[rel + 4] != 0 {
            continue;
        }
        let segs = tail[rel + 26] as usize;
        let hdr_end = rel + 27 + segs;
        if hdr_end > tail.len() {
            continue;
        }
        let seg_bytes: usize = tail[rel + 27..hdr_end].iter().map(|&b| b as usize).sum();
        if hdr_end + seg_bytes > tail.len() {
            continue;
        }
        let granule = i64::from_le_bytes(tail[rel + 6..rel + 14].try_into().ok()?);
        if granule > pre_skip {
            return Some((granule - pre_skip) as f64 / f64::from(sample_rate));
        }
    }
    None
}

#[derive(Clone, Copy)]
struct Mp3FrameInfo {
    frame_len: usize,
    sample_rate: u32,
    samples_per_frame: u32,
    side_info_len: usize,
}

fn parse_mp3_frame_header(hdr: &[u8]) -> Option<Mp3FrameInfo> {
    if hdr.len() < 4 || hdr[0] != 0xFF || (hdr[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version_bits = (hdr[1] >> 3) & 0x03; // 0=2.5, 1=reserved, 2=2, 3=1
    let layer_bits = (hdr[1] >> 1) & 0x03; // 1=III, 2=II, 3=I
    let bitrate_idx = (hdr[2] >> 4) & 0x0F;
    let sr_idx = (hdr[2] >> 2) & 0x03;
    let padding = ((hdr[2] >> 1) & 0x01) as usize;
    let channel_mode = (hdr[3] >> 6) & 0x03;

    if version_bits == 1 || layer_bits == 0 || bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3
    {
        return None;
    }
    let sr_base = match sr_idx {
        0 => 44_100u32,
        1 => 48_000,
        2 => 32_000,
        _ => return None,
    };
    let sample_rate = match version_bits {
        3 => sr_base,
        2 => sr_base / 2,
        0 => sr_base / 4,
        _ => return None,
    };

    const V1_L1: [u32; 16] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0,
    ];
    const V1_L2: [u32; 16] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
    ];
    const V1_L3: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    const V2_L1: [u32; 16] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0,
    ];
    const V2_L23: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];

    let bitrate_kbps = match (version_bits, layer_bits) {
        (3, 3) => V1_L1[bitrate_idx as usize],
        (3, 2) => V1_L2[bitrate_idx as usize],
        (3, 1) => V1_L3[bitrate_idx as usize],
        (_, 3) => V2_L1[bitrate_idx as usize],
        (_, 2 | 1) => V2_L23[bitrate_idx as usize],
        _ => return None,
    };
    if bitrate_kbps == 0 {
        return None;
    }
    let bitrate_bps = bitrate_kbps as usize * 1000;
    let (samples_per_frame, frame_len) = match (version_bits, layer_bits) {
        (_, 3) => (384, (12 * bitrate_bps / sample_rate as usize + padding) * 4),
        (3, 2) => (1152, 144 * bitrate_bps / sample_rate as usize + padding),
        (_, 2) => (1152, 144 * bitrate_bps / sample_rate as usize + padding),
        (3, 1) => (1152, 144 * bitrate_bps / sample_rate as usize + padding),
        (_, 1) => (576, 72 * bitrate_bps / sample_rate as usize + padding),
        _ => return None,
    };
    if frame_len < 4 {
        return None;
    }
    let mono = channel_mode == 3;
    let side_info_len = match (version_bits, mono) {
        (3, true) => 17,
        (3, false) => 32,
        (_, true) => 9,
        (_, false) => 17,
    };
    Some(Mp3FrameInfo {
        frame_len,
        sample_rate,
        samples_per_frame,
        side_info_len,
    })
}

fn parse_mp3_duration(audio: &[u8]) -> Option<f64> {
    let mut start = 0usize;
    if audio.len() >= 10 && &audio[0..3] == b"ID3" {
        let size = ((usize::from(audio[6] & 0x7F)) << 21)
            | ((usize::from(audio[7] & 0x7F)) << 14)
            | ((usize::from(audio[8] & 0x7F)) << 7)
            | usize::from(audio[9] & 0x7F);
        let footer = if (audio[5] & 0x10) != 0 { 10 } else { 0 };
        start = 10 + size + footer;
        if start >= audio.len() {
            return None;
        }
    }

    // Locate the first valid frame header (verify a second consecutive frame follows).
    let scan_end = audio.len().min(start + 16_384);
    let mut first_pos = None;
    let mut first_info = None;
    for pos in start..scan_end.saturating_sub(4) {
        if audio[pos] == 0xFF
            && let Some(info) = parse_mp3_frame_header(&audio[pos..])
            && pos + info.frame_len + 4 <= audio.len()
            && parse_mp3_frame_header(&audio[pos + info.frame_len..]).is_some()
        {
            first_pos = Some(pos);
            first_info = Some(info);
            break;
        }
    }
    let pos = first_pos?;
    let info = first_info?;

    // Check Xing / Info header inside the first frame.
    let xing_off = pos + 4 + info.side_info_len;
    if xing_off + 12 <= audio.len()
        && (&audio[xing_off..xing_off + 4] == b"Xing" || &audio[xing_off..xing_off + 4] == b"Info")
    {
        let flags = u32::from_be_bytes(audio[xing_off + 4..xing_off + 8].try_into().ok()?);
        if (flags & 0x01) != 0 {
            let frames = u32::from_be_bytes(audio[xing_off + 8..xing_off + 12].try_into().ok()?);
            if frames > 0 {
                return Some(
                    f64::from(frames) * f64::from(info.samples_per_frame)
                        / f64::from(info.sample_rate),
                );
            }
        }
    }

    // Check VBRI header at fixed offset 36 from frame start.
    let vbri_off = pos + 4 + 32;
    if vbri_off + 18 <= audio.len() && &audio[vbri_off..vbri_off + 4] == b"VBRI" {
        let frames = u32::from_be_bytes(audio[vbri_off + 14..vbri_off + 18].try_into().ok()?);
        if frames > 0 {
            return Some(
                f64::from(frames) * f64::from(info.samples_per_frame) / f64::from(info.sample_rate),
            );
        }
    }

    // Walk consecutive MPEG frames (handles both CBR and raw VBR streams without Xing).
    let mut cur = pos;
    let mut total_secs = 0.0f64;
    let mut frames = 0usize;
    while cur + 4 <= audio.len() {
        if audio[cur..].starts_with(b"TAG") && audio.len() - cur <= 128 {
            break;
        }
        let Some(finfo) = parse_mp3_frame_header(&audio[cur..]) else {
            // Only accept a clean frame stream reaching EOF (or trailing ID3v1 tag).
            return None;
        };
        if cur + finfo.frame_len > audio.len() {
            break;
        }
        total_secs += f64::from(finfo.samples_per_frame) / f64::from(finfo.sample_rate);
        frames += 1;
        cur += finfo.frame_len;
    }
    if frames > 0 && total_secs > 0.0 {
        Some(total_secs)
    } else {
        None
    }
}

fn path(path: &std::path::Path) -> anyhow::Result<&str> {
    path.to_str().context("temporary path isn't UTF-8")
}

/// Runs ffmpeg and returns what it wrote to stdout.
async fn ffmpeg(args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .kill_on_drop(true);
    let result = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .context("ffmpeg took too long")?
        .context("running ffmpeg (is it installed?)")?;
    if !result.status.success() {
        bail!(
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(result.stdout)
}

/// The bars Discord draws: the loudest sample in each slice of the clip, scaled so the
/// loudest slice is 255.
fn waveform(samples: &[i16], seconds: f64) -> Vec<u8> {
    let bars = ((seconds * BARS_PER_SECOND).ceil() as usize).clamp(1, MAX_BARS);
    let size = samples.len().div_ceil(bars).max(1);
    let peaks: Vec<u32> = samples
        .chunks(size)
        .map(|slice| {
            slice
                .iter()
                .map(|s| s.unsigned_abs() as u32)
                .max()
                .unwrap_or(0)
        })
        .collect();
    let loudest = peaks.iter().copied().max().unwrap_or(0).max(1);
    peaks
        .into_iter()
        .map(|peak| (peak * 255 / loudest) as u8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_bars() {
        // One second: ten bars, the loudest at 255.
        let mut samples = vec![0i16; 8000];
        samples[100] = 1000;
        samples[7999] = -2000;
        let bars = waveform(&samples, 1.0);
        assert_eq!(bars.len(), 10);
        assert_eq!(bars[0], 127);
        assert_eq!(bars[9], 255);
        assert_eq!(bars[5], 0);
        // A long clip still has at most 256 bars, and silence doesn't divide by zero.
        assert_eq!(waveform(&vec![0; 8000 * 60], 60.0).len(), 256);
    }

    #[tokio::test]
    async fn prepares_a_clip() {
        // Two seconds of a tone, as WAV from ffmpeg itself.
        let wav = ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-f",
            "wav",
            "-",
        ])
        .await
        .unwrap();
        let clip = prepare(&wav).await.unwrap();
        assert!((clip.seconds - 2.0).abs() < 0.05, "{}", clip.seconds);
        assert_eq!(clip.waveform.len(), 20);
        assert_eq!(&clip.ogg[..4], b"OggS");
    }

    #[tokio::test]
    async fn duration_secs_parses_wav_ogg_and_mp3() {
        // Real seekable WAV file has exact `data` chunk size for fast in-memory parsing.
        let dir = tempfile::tempdir().unwrap();
        let wav_path = dir.path().join("tone.wav");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            path(&wav_path).unwrap(),
        ])
        .await
        .unwrap();
        let wav = tokio::fs::read(&wav_path).await.unwrap();
        let wav_in_mem = parse_wav_duration(&wav).expect("WAV in-memory parse");
        let wav_dur = duration_secs(&wav).await.unwrap();
        assert!((wav_in_mem - 2.0).abs() < 0.05, "{wav_in_mem}");
        assert!((wav_dur - 2.0).abs() < 0.05, "{wav_dur}");

        // Piped WAV (0xFFFFFFFF data chunk) falls back cleanly to ffprobe/PCM decode.
        let piped_wav = ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-f",
            "wav",
            "-",
        ])
        .await
        .unwrap();
        let piped_dur = duration_secs(&piped_wav).await.unwrap();
        assert!((piped_dur - 2.0).abs() < 0.05, "{piped_dur}");

        let ogg = prepare(&wav).await.unwrap().ogg;
        let ogg_in_mem = parse_ogg_duration(&ogg).expect("OGG Opus in-memory parse");
        let ogg_dur = duration_secs(&ogg).await.unwrap();
        assert!((ogg_in_mem - 2.0).abs() < 0.08, "{ogg_in_mem}");
        assert!((ogg_dur - 2.0).abs() < 0.08, "{ogg_dur}");

        let mp3 = ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-f",
            "mp3",
            "-",
        ])
        .await
        .unwrap();
        let mp3_in_mem = parse_mp3_duration(&mp3).expect("MP3 in-memory parse");
        let mp3_dur = duration_secs(&mp3).await.unwrap();
        assert!((mp3_in_mem - 2.0).abs() < 0.08, "{mp3_in_mem}");
        assert!((mp3_dur - 2.0).abs() < 0.08, "{mp3_dur}");
    }
}
