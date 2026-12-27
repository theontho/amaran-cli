//! Media program sources and frame decoding (port of the pure parts of
//! `src/ble/media.ts`). Locating and spawning ffmpeg is left to the caller.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::util::js_round;

/// A crop rectangle in source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Sample media kind for client-pushed sample streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleMedia {
    Audio,
    Image,
}

/// Where a media program gets its frames (`MediaSourceSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum MediaSource {
    Samples {
        media: SampleMedia,
    },
    AudioFile {
        file: String,
    },
    Microphone {
        device: u8,
    },
    ImageFile {
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<Region>,
    },
    Camera {
        device: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<Region>,
    },
}

impl MediaSource {
    /// Parses and validates a JSON media source.
    pub fn from_json(value: &serde_json::Value) -> Result<Self> {
        let source: MediaSource = serde_json::from_value(value.clone())?;
        source.validate()?;
        Ok(source)
    }

    /// Range checks serde cannot express (device 0..=64, positive region size).
    pub fn validate(&self) -> Result<()> {
        let mut issues = Vec::new();
        match self {
            MediaSource::Microphone { device } | MediaSource::Camera { device, .. }
                if *device > 64 =>
            {
                issues.push("Media device must be between 0 and 64".to_owned());
            }
            _ => {}
        }
        if let Some(region) = self.region()
            && (region.width == 0 || region.height == 0)
        {
            issues.push("Media region width and height must be positive".to_owned());
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(Error::Schema(issues))
        }
    }

    pub fn region(&self) -> Option<&Region> {
        match self {
            MediaSource::ImageFile { region, .. } | MediaSource::Camera { region, .. } => {
                region.as_ref()
            }
            _ => None,
        }
    }

    /// Whether this source produces audio (RMS) samples.
    pub fn is_audio(&self) -> bool {
        match self {
            MediaSource::Samples { media } => *media == SampleMedia::Audio,
            MediaSource::AudioFile { .. } | MediaSource::Microphone { .. } => true,
            MediaSource::ImageFile { .. } | MediaSource::Camera { .. } => false,
        }
    }
}

/// One media frame reduced to a control value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MediaSample {
    Audio { rms: f64 },
    Image { rgb: [u8; 3] },
}

impl MediaSample {
    /// Parses and validates a JSON sample (`rms` in 0..=1, or integer `rgb` triplet).
    pub fn from_json(value: &serde_json::Value) -> Result<Self> {
        let invalid = || Error::Schema(vec!["Invalid media sample".to_owned()]);
        // Both variants are strict objects with exactly one key.
        if value.as_object().is_none_or(|object| object.len() != 1) {
            return Err(invalid());
        }
        let sample: MediaSample = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
        if let MediaSample::Audio { rms } = sample
            && !(0.0..=1.0).contains(&rms)
        {
            return Err(invalid());
        }
        Ok(sample)
    }

    pub fn is_audio(&self) -> bool {
        matches!(self, MediaSample::Audio { .. })
    }
}

/// RMS of a mono little-endian `f32` PCM frame, capped at 1.
pub fn decode_audio(data: &[u8]) -> Result<MediaSample> {
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return Err(Error::invalid("Invalid PCM frame"));
    }
    let mut squares = 0.0f64;
    for chunk in data.as_chunks::<4>().0 {
        let value = f64::from(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        if !value.is_finite() {
            return Err(Error::invalid("Nonfinite audio sample"));
        }
        squares += value * value;
    }
    let rms = (squares / (data.len() / 4) as f64).sqrt().min(1.0);
    Ok(MediaSample::Audio { rms })
}

/// Average color of an `rgb24` frame.
pub fn decode_image(data: &[u8]) -> Result<MediaSample> {
    let (chunks, remainder) = data.as_chunks::<3>();
    if chunks.is_empty() || !remainder.is_empty() {
        return Err(Error::invalid("Invalid RGB frame"));
    }
    let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
    for &[pr, pg, pb] in chunks {
        r += u64::from(pr);
        g += u64::from(pg);
        b += u64::from(pb);
    }
    let pixels = chunks.len() as f64;
    let rgb = [r, g, b].map(|sum| js_round(sum as f64 / pixels) as u8);
    Ok(MediaSample::Image { rgb })
}

/// ffmpeg arguments and framing for a media source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaCommand {
    pub args: Vec<String>,
    pub frame_bytes: usize,
    pub audio: bool,
}

/// Builds the ffmpeg arguments for a capture source (`mediaCommand` minus
/// executable discovery). `file` must be the canonicalized path of a regular
/// file for file sources; `macos` selects AVFoundation live capture.
pub fn media_command(
    source: &MediaSource,
    file: Option<&Path>,
    macos: bool,
) -> Result<MediaCommand> {
    if matches!(source, MediaSource::Samples { .. }) {
        return Err(Error::invalid(
            "Numeric sample streams do not start a media process",
        ));
    }
    if let MediaSource::Camera {
        region: Some(region),
        ..
    } = source
        && (u64::from(region.x) + u64::from(region.width) > 1280
            || u64::from(region.y) + u64::from(region.height) > 720)
    {
        return Err(Error::invalid(
            "Camera crop is outside the 1280x720 capture",
        ));
    }
    let audio = source.is_audio();
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-threads",
        "1",
        "-protocol_whitelist",
        "file,pipe",
    ]
    .map(String::from)
    .to_vec();
    match source {
        MediaSource::AudioFile { .. } | MediaSource::ImageFile { .. } => {
            let file = file.ok_or_else(|| Error::invalid("Media source must be a local file"))?;
            args.push("-re".into());
            if matches!(source, MediaSource::ImageFile { .. }) {
                args.extend(["-loop", "1", "-framerate", "2"].map(String::from));
            }
            args.push("-i".into());
            args.push(file.to_string_lossy().into_owned());
        }
        MediaSource::Microphone { device } | MediaSource::Camera { device, .. } => {
            if !macos {
                return Err(Error::invalid(
                    "Live camera/microphone capture currently requires macOS",
                ));
            }
            args.extend(["-f", "avfoundation"].map(String::from));
            let camera = matches!(source, MediaSource::Camera { .. });
            if camera {
                args.extend(
                    [
                        "-pixel_format",
                        "nv12",
                        "-framerate",
                        "30",
                        "-video_size",
                        "1280x720",
                    ]
                    .map(String::from),
                );
            }
            args.push("-i".into());
            args.push(if camera {
                format!("{device}:none")
            } else {
                format!("none:{device}")
            });
        }
        MediaSource::Samples { .. } => unreachable!("rejected above"),
    }
    args.extend(["-threads", "1"].map(String::from));
    if audio {
        args.extend(["-vn", "-ac", "1", "-ar", "16000", "-f", "f32le", "pipe:1"].map(String::from));
    } else {
        let crop = source
            .region()
            .map(|r| format!("crop={}:{}:{}:{},", r.width, r.height, r.x, r.y))
            .unwrap_or_default();
        args.extend([
            "-an".into(),
            "-vf".into(),
            format!("{crop}fps=2,scale=32:32"),
            "-pix_fmt".into(),
            "rgb24".into(),
            "-f".into(),
            "rawvideo".into(),
            "pipe:1".into(),
        ]);
    }
    Ok(MediaCommand {
        args,
        frame_bytes: if audio { 8000 * 4 } else { 32 * 32 * 3 },
        audio,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_image_averages_rgb_triplets_and_rejects_invalid_lengths() {
        assert_eq!(
            decode_image(&[0, 255, 0, 255, 0, 0]).unwrap(),
            MediaSample::Image { rgb: [128, 128, 0] }
        );
        assert_eq!(
            decode_image(&[10, 20, 30, 30, 40, 50, 50, 60, 70]).unwrap(),
            MediaSample::Image { rgb: [30, 40, 50] }
        );
        assert!(decode_image(&[]).is_err());
        assert!(decode_image(&[1, 2]).is_err());
        assert!(decode_image(&[1, 2, 3, 4]).is_err());
    }
}
