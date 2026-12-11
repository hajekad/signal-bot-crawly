//! Audio files: what format a clip is in, and conversion through ffmpeg when it's installed.
//! Conversion runs over pipes, so no audio touches the disk.

use std::io::Write;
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
#[cfg(test)]
fn wav_from_pcm16(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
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
    let mut child = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0", "-vn"])
        .args(options)
        .args(["-f", "mp3", "pipe:1"])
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
