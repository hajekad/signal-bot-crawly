//! Media conversion through ffmpeg when installed. All input and output use pipes.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

/// Longest stretch of a received clip the model hears, in seconds.
pub const MAX_LISTEN_SECS: u32 = 600;

/// An audio file's MIME type, file extension and the format name chat APIs use, from its
/// first bytes.
pub fn kind(bytes: &[u8]) -> Option<(&'static str, &'static str, &'static str)> {
    if bytes.starts_with(b"ID3")
        || (bytes.len() > 1 && bytes[0] == 0xFF && matches!(bytes[1], 0xFB | 0xF3 | 0xF2))
    {
        Some(("audio/mpeg", "mp3", "mp3"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some(("audio/wav", "wav", "wav"))
    } else if bytes.starts_with(b"OggS") {
        Some(("audio/ogg", "ogg", "ogg"))
    } else if bytes.starts_with(b"fLaC") {
        Some(("audio/flac", "flac", "flac"))
    } else if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        Some(("audio/mp4", "m4a", "aac"))
    } else if bytes.len() > 1 && bytes[0] == 0xFF && bytes[1] & 0xF6 == 0xF0 {
        Some(("audio/aac", "aac", "aac"))
    } else {
        None
    }
}

/// Raw 16-bit little-endian PCM wrapped in a WAV header.
pub fn wav_from_pcm16(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate * channels as u32 * 2;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// `input` re-encoded as MP3 by ffmpeg with the given output options; None when ffmpeg is
/// missing or fails.
fn ffmpeg_mp3(input: &[u8], options: &[&str]) -> Option<Vec<u8>> {
    let mut args = vec!["-i", "pipe:0", "-vn"];
    args.extend_from_slice(options);
    args.extend_from_slice(&["-f", "mp3", "pipe:1"]);
    ffmpeg(input, &args)
}

/// ffmpeg with `args` (input and output included), `input` on stdin; its stdout, or None when
/// ffmpeg is missing or fails.
pub fn ffmpeg(input: &[u8], args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let data = input.to_vec();
    // Written from another thread: ffmpeg's output would fill the pipe while we still write
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let out = child.wait_with_output().ok()?;
    let _ = writer.join();
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// One small, silent contact sheet. Restrict the input to known containers
/// and pipes: a received playlist or external media reference must not make
/// ffmpeg open files or network connections. Partial tiles cover short clips.
pub fn video_preview(input: &[u8]) -> Option<Vec<u8>> {
    let container = if input.get(4..8) == Some(b"ftyp") {
        "mov"
    } else if input.starts_with(b"\x1a\x45\xdf\xa3") {
        "matroska"
    } else {
        return None;
    };
    ffmpeg(
        input,
        &[
            "-timelimit",
            "6",
            "-max_alloc",
            "67108864",
            "-protocol_whitelist",
            "pipe",
            "-threads",
            "1",
            "-max_pixels",
            "16777216",
            "-f",
            container,
            "-i",
            "pipe:0",
            "-map",
            "0:V:0",
            "-an",
            "-sn",
            "-dn",
            "-filter_threads",
            "1",
            "-vf",
            "select='isnan(prev_selected_t)+gte(t-prev_selected_t,selected_n)',\
                scale=320:240:force_original_aspect_ratio=decrease,\
                pad=320:240:(ow-iw)/2:(oh-ih)/2,setsar=1,tile=3x2",
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "mjpeg",
            "pipe:1",
        ],
    )
}

/// Whether ffmpeg can be run here.
pub fn has_ffmpeg() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Whether `bytes` really is playable audio: a known format that ffmpeg (when installed)
/// decodes from start to end into at least a second of sound that isn't silence.
pub fn check(bytes: &[u8]) -> Result<(), String> {
    if kind(bytes).is_none() {
        return Err("not an audio file".to_string());
    }
    if !has_ffmpeg() {
        return Ok(());
    }
    let pcm = ffmpeg(
        bytes,
        &[
            "-i", "pipe:0", "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
        ],
    )
    .ok_or("the audio doesn't decode")?;
    if pcm.len() < 8000 * 2 {
        return Err("the audio is shorter than a second".to_string());
    }
    let peak = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s).unsigned_abs())
        .max()
        .unwrap_or(0);
    if peak < 100 {
        return Err("the audio is silent".to_string());
    }
    Ok(())
}

/// Any audio as call audio: 48 kHz mono 16-bit PCM.
pub fn to_call_pcm(bytes: &[u8]) -> Option<Vec<u8>> {
    ffmpeg(
        bytes,
        &[
            "-i", "pipe:0", "-vn", "-ac", "1", "-ar", "48000", "-f", "s16le", "pipe:1",
        ],
    )
}

/// Speech as a Signal voice message: AAC in ADTS frames, like the apps record.
pub fn to_voice_note(bytes: &[u8]) -> Option<Vec<u8>> {
    ffmpeg(
        bytes,
        &[
            "-i", "pipe:0", "-vn", "-ac", "1", "-ar", "44100", "-c:a", "aac", "-b:a", "64k", "-f",
            "adts", "pipe:1",
        ],
    )
}

/// Audio streamed from `source` (any format ffmpeg reads) decoded to call audio as it
/// arrives; `on_pcm` gets each chunk and returns false to stop early. False when ffmpeg
/// couldn't run or decoded nothing.
pub fn stream_to_call_pcm(
    mut source: Box<dyn Read + Send>,
    mut on_pcm: impl FnMut(&[u8]) -> bool,
) -> bool {
    let Ok(mut child) = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0", "-vn"])
        .args(["-ac", "1", "-ar", "48000", "-f", "s16le", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return false;
    };
    let feeder = std::thread::spawn(move || {
        let _ = std::io::copy(&mut source, &mut stdin);
    });
    let mut any = false;
    let mut chunk = vec![0u8; 9600];
    // Whole samples only
    let mut carry: Vec<u8> = Vec::new();
    loop {
        match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                carry.extend_from_slice(&chunk[..n]);
                let whole = carry.len() & !1;
                if whole == 0 {
                    continue;
                }
                any = true;
                let keep_going = on_pcm(&carry[..whole]);
                carry.drain(..whole);
                if !keep_going {
                    let _ = child.kill();
                    break;
                }
            }
        }
    }
    let _ = child.wait();
    let _ = feeder.join();
    any
}

/// Call audio (48 kHz) as a 16 kHz WAV for speech recognition. ffmpeg's resampler filters
/// before decimation; a plain three-sample average aliases high speech frequencies into words.
pub fn call_pcm_to_wav16k(pcm: &[u8]) -> Vec<u8> {
    if has_ffmpeg() {
        if let Some(samples) = ffmpeg(
            pcm,
            &[
                "-f", "s16le", "-ar", "48000", "-ac", "1", "-i", "pipe:0", "-vn", "-ac", "1",
                "-ar", "16000", "-f", "s16le", "pipe:1",
            ],
        ) {
            return wav_from_pcm16(&samples, 16_000, 1);
        }
    }
    let samples: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    let mut out = Vec::with_capacity(samples.len() / 3 * 2);
    for three in samples.as_chunks::<3>().0 {
        let avg = (three[0] as i32 + three[1] as i32 + three[2] as i32) / 3;
        out.extend_from_slice(&(avg as i16).to_le_bytes());
    }
    wav_from_pcm16(&out, 16_000, 1)
}

/// A received clip in a form the listening model takes: MP3, capped at `MAX_LISTEN_SECS`.
/// Without ffmpeg, the original file and its format.
pub fn for_listening(bytes: &[u8]) -> Option<(Vec<u8>, &'static str)> {
    let limit = MAX_LISTEN_SECS.to_string();
    if let Some(mp3) = ffmpeg_mp3(bytes, &["-t", &limit, "-ac", "2", "-b:a", "128k"]) {
        return Some((mp3, "mp3"));
    }
    kind(bytes).map(|(_, _, format)| (bytes.to_vec(), format))
}

/// A made song as something Signal plays: compressed formats stay, WAV becomes MP3 when ffmpeg
/// is there. (MIME type, extension, bytes)
pub fn for_sending(bytes: Vec<u8>) -> (&'static str, &'static str, Vec<u8>) {
    match kind(&bytes) {
        Some(("audio/wav", ..)) => match ffmpeg_mp3(&bytes, &["-b:a", "256k"]) {
            Some(mp3) => ("audio/mpeg", "mp3", mp3),
            None => ("audio/wav", "wav", bytes),
        },
        Some((mime, ext, _)) => (mime, ext, bytes),
        None => ("application/octet-stream", "bin", bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_preview_uses_only_the_clip_and_flushes_short_tiles() {
        assert!(video_preview(b"#EXTM3U\nfile:///ignore").is_none());
        if !has_ffmpeg() {
            return;
        }
        let clip = ffmpeg(
            &[],
            &[
                "-f",
                "lavfi",
                "-i",
                "color=red:size=160x90:rate=5",
                "-t",
                "0.4",
                "-c:v",
                "mpeg4",
                "-movflags",
                "frag_keyframe+empty_moov",
                "-f",
                "mp4",
                "pipe:1",
            ],
        )
        .unwrap();
        let preview = video_preview(&clip).unwrap();
        assert!(preview.starts_with(b"\xff\xd8\xff"));
        assert!(preview.ends_with(b"\xff\xd9"));
    }

    #[test]
    fn test_kind_from_magic_bytes() {
        assert_eq!(kind(b"ID3\x04\x00").map(|k| k.1), Some("mp3"));
        assert_eq!(kind(&[0xFF, 0xFB, 0x90]).map(|k| k.1), Some("mp3"));
        assert_eq!(kind(b"OggS\x00\x02").map(|k| k.1), Some("ogg"));
        assert_eq!(kind(b"\x00\x00\x00\x20ftypM4A ").map(|k| k.2), Some("aac"));
        assert_eq!(kind(&[0xFF, 0xF1, 0x50]).map(|k| k.1), Some("aac"));
        assert_eq!(kind(b"%PDF-1.7"), None);
    }

    #[test]
    fn test_ffmpeg_turns_wav_into_mp3_when_installed() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let pcm: Vec<u8> = (0..48000u32 * 2)
            .flat_map(|i| (((i as f32 * 0.05).sin() * 8000.0) as i16).to_le_bytes())
            .collect();
        let (mime, ext, mp3) = for_sending(wav_from_pcm16(&pcm, 48000, 2));
        assert_eq!((mime, ext), ("audio/mpeg", "mp3"));
        assert_eq!(kind(&mp3).map(|k| k.1), Some("mp3"));
        assert_eq!(for_listening(&mp3).map(|l| l.1), Some("mp3"));
        assert!(check(&mp3).is_ok());
        let silent = wav_from_pcm16(&vec![0u8; 48000 * 4], 48000, 2);
        assert!(check(&silent).is_err());
        let mut broken = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
        broken.extend(std::iter::repeat_n(0x55u8, 4000));
        assert!(check(&broken).is_err());
        assert!(check(b"%PDF-1.7 not audio").is_err());
    }

    #[test]
    fn test_call_audio_downsamples_to_16k_wav() {
        let pcm: Vec<u8> = [100i16, 200, 300, -3, -3, -3]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let wav = call_pcm_to_wav16k(&pcm);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16000);
        assert!(wav.len() > 44);
    }

    #[test]
    fn test_call_audio_resampling_removes_aliases() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        // 12 kHz is above the output Nyquist frequency. A plain decimator folds it into a loud
        // 4 kHz tone; a real resampler removes it.
        let pcm: Vec<u8> = (0..9600)
            .flat_map(|i| {
                let sample = ((i as f32 * 0.25 * std::f32::consts::TAU).sin() * 10000.0) as i16;
                sample.to_le_bytes()
            })
            .collect();
        let wav = call_pcm_to_wav16k(&pcm);
        let sum: u64 = wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| {
                let v = i16::from_le_bytes(*b) as i64;
                (v * v) as u64
            })
            .sum();
        let samples = (wav.len() - 44) / 2;
        assert!(samples > 1000);
        let rms = (sum as f64 / samples as f64).sqrt();
        assert!(rms < 100.0, "aliased tone remained at RMS {}", rms);
    }

    #[test]
    fn test_speech_becomes_voice_note_and_call_audio_when_ffmpeg_installed() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let pcm: Vec<u8> = (0..48000u32)
            .flat_map(|i| (((i as f32 * 0.05).sin() * 8000.0) as i16).to_le_bytes())
            .collect();
        let wav = wav_from_pcm16(&pcm, 48000, 1);
        let aac = to_voice_note(&wav).unwrap();
        assert_eq!(kind(&aac).map(|k| k.1), Some("aac"));
        let back = to_call_pcm(&aac).unwrap();
        assert!(
            back.len() > 90_000 && back.len() < 110_000,
            "{}",
            back.len()
        );
        let mut got = 0;
        assert!(stream_to_call_pcm(
            Box::new(std::io::Cursor::new(aac)),
            |c| {
                got += c.len();
                true
            }
        ));
        assert!(got > 90_000);
    }

    #[test]
    fn test_wav_header_wraps_pcm() {
        let wav = wav_from_pcm16(&[0u8; 8], 48000, 2);
        assert_eq!(wav.len(), 52);
        assert_eq!(kind(&wav).map(|k| k.1), Some("wav"));
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 48000);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
    }
}
