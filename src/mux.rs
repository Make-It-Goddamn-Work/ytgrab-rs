//! Muxing and metadata handling via ffmpeg.

use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

use crate::error::{Error, Result};

#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub title: String,
    pub uploader: Option<String>,
    pub artist: Option<String>,
    pub description: Option<String>,
    pub webpage_url: Option<String>,
    pub duration: Option<u64>,
}

pub async fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Merge a video-only and an audio-only file into `out` (stream copy).
pub async fn merge(video: &Path, audio: &Path, out: &Path, meta: &Meta) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(video)
        .arg("-i")
        .arg(audio)
        .arg("-map")
        .arg("0:v:0")
        .arg("-map")
        .arg("1:a:0")
        .arg("-c")
        .arg("copy");

    if !meta.title.is_empty() {
        cmd.arg("-metadata").arg(format!("title={}", meta.title));
    }
    if let Some(artist) = &meta.artist {
        cmd.arg("-metadata").arg(format!("artist={artist}"));
    }
    if let Some(desc) = &meta.description {
        cmd.arg("-metadata").arg(format!("description={desc}"));
    }
    if let Some(url) = &meta.webpage_url {
        cmd.arg("-metadata").arg(format!("comment={url}"));
    }

    cmd.arg(out);

    run_ffmpeg(&mut cmd).await
}

/// Re-encode the audio track into a standalone file (e.g. mp3).
pub async fn extract_audio(input: &Path, out: &Path, codec: &str, bitrate: Option<&str>) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(input)
        .arg("-vn")
        .arg("-c:a")
        .arg(codec);
    if let Some(b) = bitrate {
        cmd.arg("-b:a").arg(b);
    }
    cmd.arg(out);
    run_ffmpeg(&mut cmd).await
}

/// Remux a single file into a container (e.g. webm -> mp4) without re-encoding.
pub async fn remux(input: &Path, out: &Path, meta: &Meta) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(input)
        .arg("-c")
        .arg("copy");
    if !meta.title.is_empty() {
        cmd.arg("-metadata").arg(format!("title={}", meta.title));
    }
    cmd.arg(out);
    run_ffmpeg(&mut cmd).await
}

/// Put a thumbnail, subtitles and metadata into a finished file.
///
/// Works in place: the result is written next to the file and renamed over it.
pub async fn embed(
    input: &Path,
    meta: &Meta,
    thumbnail: Option<&Path>,
    subtitles: Option<&Path>,
) -> Result<()> {
    let ext = input
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_audio = matches!(
        ext.as_str(),
        "mp3" | "m4a" | "aac" | "opus" | "flac" | "wav" | "ogg"
    );
    let tmp = input.with_file_name(format!(".ytgrab-embed.{}", ext));

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(input);
    // Track the input index of each extra stream, in the order ffmpeg sees them.
    let mut next_input = 1usize;
    let mut thumbnail_index = None;
    let mut subtitle_index = None;
    if let Some(t) = thumbnail {
        cmd.arg("-i").arg(t);
        thumbnail_index = Some(next_input);
        next_input += 1;
    }
    if let Some(s) = subtitles {
        cmd.arg("-i").arg(s);
        subtitle_index = Some(next_input);
    }

    cmd.arg("-map").arg("0");
    if let Some(i) = thumbnail_index {
        cmd.arg("-map").arg(i.to_string());
    }
    if let Some(i) = subtitle_index {
        cmd.arg("-map").arg(i.to_string());
    }
    cmd.arg("-c").arg("copy");

    if subtitles.is_some() {
        let codec = if matches!(ext.as_str(), "mp4" | "m4a" | "m4b") {
            "mov_text"
        } else {
            "srt"
        };
        cmd.arg("-c:s").arg(codec);
    }

    if thumbnail_index.is_some() {
        if is_audio {
            // An ID3 attached picture.
            cmd.arg("-c:v").arg("mjpeg")
                .arg("-id3v2_version").arg("3")
                .arg("-metadata:s:v").arg("title=Album cover")
                .arg("-metadata:s:v").arg("comment=Cover (front)");
        } else {
            cmd.arg("-c:v:1").arg("mjpeg")
                .arg("-disposition:v:1").arg("attached_pic");
        }
    }

    if !meta.title.is_empty() {
        cmd.arg("-metadata").arg(format!("title={}", meta.title));
    }
    if let Some(artist) = &meta.artist {
        cmd.arg("-metadata").arg(format!("artist={artist}"));
        cmd.arg("-metadata").arg(format!("album_artist={artist}"));
    }
    if let Some(url) = &meta.webpage_url {
        cmd.arg("-metadata").arg(format!("comment={url}"));
    }
    if let Some(duration) = meta.duration {
        cmd.arg("-metadata").arg(format!("duration={duration}"));
    }

    cmd.arg(&tmp);
    run_ffmpeg(&mut cmd).await?;
    tokio::fs::rename(&tmp, input).await?;
    Ok(())
}

async fn run_ffmpeg(cmd: &mut Command) -> Result<()> {
    let output = cmd.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Ffmpeg(stderr.trim().to_string()));
    }
    Ok(())
}
