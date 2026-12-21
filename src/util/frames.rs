//! Turning GIFs and videos into a few grid images a model can look at.
//!
//! Models read still images, not video. Like voltgpt, the bot takes about three frames per
//! second and tiles them into grids. ffmpeg does all of it in one run (`fps` picks the frames,
//! `scale` + `pad` fit each one into a square cell, `tile` lays them out), so there's no image
//! code here. `ffmpeg` and `ffprobe` must be installed on the server.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::media::MediaKind;

/// Frames per second to take from short clips. Long ones get fewer, spread over the clip.
const FPS: f64 = 3.0;
/// How long ffmpeg (or ffprobe) may take for one file.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Used when ffprobe can't tell how long the file is.
const UNKNOWN_DURATION_SECS: f64 = 10.0;
/// Largest width or height `to_png` will write (pixels). Bigger pictures are scaled down,
/// keeping their shape; smaller ones stay their own size.
const MAX_PNG_SIDE: u32 = 4096;

/// The files are from strangers, and ffmpeg guesses their format from the contents. Some
/// formats it knows (playlists like HLS, `concat` lists) can tell it to open other files or
/// URLs, so only the formats the bot needs are allowed (MP4/MOV, WebM/MKV, GIF), and only
/// local files may be opened.
const SAFE_INPUT: [&str; 4] = [
    "-format_whitelist",
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,gif",
    "-protocol_whitelist",
    "file",
];

/// The same, for still pictures: plain image files (`image2` and the `*_pipe` readers) and
/// the MP4-like containers HEIC and AVIF come in, which the `mov` reader opens.
const SAFE_IMAGE_INPUT: [&str; 4] = [
    "-format_whitelist",
    "image2,bmp_pipe,tiff_pipe,png_pipe,jpeg_pipe,webp_pipe,mov,mp4,m4a,3gp,3g2,mj2",
    "-protocol_whitelist",
    "file",
];

/// How the frames of one file are laid out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// Width and height of one frame in the grid, in pixels.
    pub cell: u32,
    /// The most columns (and rows) in one grid.
    pub max_side: u32,
    /// The most grids for one file.
    pub max_grids: u32,
}

impl Layout {
    /// Videos: up to 10 grids of 9×9 small frames (voltgpt's setting). GIFs: grids of 3×3
    /// larger frames, since they're usually short and the detail matters more.
    pub fn for_kind(kind: MediaKind) -> Layout {
        match kind {
            MediaKind::Video => Layout {
                cell: 100,
                max_side: 9,
                max_grids: 10,
            },
            _ => Layout {
                cell: 400,
                max_side: 3,
                max_grids: 10,
            },
        }
    }

    /// Bounded variant of [`Layout::for_kind`] for callers (like `media::load_small`) that
    /// want at most `max_images` grids, each already sized to fit within `max_side` × `max_side`
    /// pixels (`cell * layout.max_side <= max_side`, never upscaling past the base cell size).
    pub fn for_kind_bounded(kind: MediaKind, max_images: usize, max_side: u32) -> Layout {
        let base = Self::for_kind(kind);
        let max_grids = u32::try_from(max_images)
            .unwrap_or(u32::MAX)
            .min(base.max_grids)
            .max(1);
        let cell = base.cell.min((max_side / base.max_side).max(1));
        Layout {
            cell,
            max_side: base.max_side,
            max_grids,
        }
    }

    fn max_frames(&self) -> u32 {
        self.max_side * self.max_side * self.max_grids
    }
}

/// Picks the frame rate and the grid shape (columns, rows) for a clip of `duration` seconds.
/// Short clips get a grid just big enough for their frames, instead of a mostly empty 9×9.
fn plan(duration: f64, layout: Layout) -> (f64, u32, u32) {
    let duration = if !duration.is_finite() || duration <= 0.0 {
        UNKNOWN_DURATION_SECS
    } else {
        duration
    };
    let fps = FPS.min(f64::from(layout.max_frames()) / duration);
    let frames = ((duration * fps).ceil() as u32).clamp(1, layout.max_frames());
    let per_grid = frames.min(layout.max_side * layout.max_side);
    let columns = (f64::from(per_grid).sqrt().ceil() as u32).max(1);
    let rows = per_grid.div_ceil(columns);
    (fps, columns, rows)
}

/// At most this many files go through ffprobe and ffmpeg at once. Each run takes a CPU core
/// or more, and a chat question with many videos would otherwise start them all together.
const MAX_RUNS: usize = 2;
static RUNS: Semaphore = Semaphore::const_new(MAX_RUNS);

/// Returns the frame grids of a GIF or video as PNG files. Waits its turn when
/// [`MAX_RUNS`] files are already being read.
pub async fn frame_grids(data: &[u8], layout: Layout) -> anyhow::Result<Vec<Vec<u8>>> {
    // Held until the grids are read back. The semaphore is never closed, so this can't fail.
    let _turn = RUNS.acquire().await.context("waiting for ffmpeg")?;
    // ffmpeg needs a real file: MP4s can't always be read from a pipe. The folder and
    // everything in it is deleted when `dir` is dropped.
    let dir = tempfile::tempdir().context("creating a temporary folder")?;
    let input = dir.path().join("input");
    tokio::fs::write(&input, data).await?;

    let duration = probe_duration(&input).await?.unwrap_or(0.0);
    let (fps, columns, rows) = plan(duration, layout);
    let cell = layout.cell;
    // `eof_action=pass`: by default `fps` rounds the last frame away when the clip ends
    // before its next pick, which drops the only frame of a still (one-frame) GIF.
    let filter = format!(
        "fps={fps}:eof_action=pass,\
         scale={cell}:{cell}:force_original_aspect_ratio=decrease,\
         pad={cell}:{cell}:(ow-iw)/2:(oh-ih)/2:color=white,\
         tile={columns}x{rows}:color=white"
    );
    let output = dir.path().join("grid_%03d.png");
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "2",
        ])
        .args(SAFE_INPUT)
        .arg("-i")
        .arg(&input)
        .args([
            "-threads",
            "2",
            "-vf",
            &filter,
            "-frames:v",
            &layout.max_grids.to_string(),
        ])
        .arg(&output)
        .stdin(Stdio::null())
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

    // ffmpeg numbers the grids grid_001.png, grid_002.png, ...
    let mut grids = Vec::new();
    for n in 1..=layout.max_grids {
        let path = dir.path().join(format!("grid_{n:03}.png"));
        match tokio::fs::read(&path).await {
            Ok(png) => grids.push(png),
            Err(_) => break,
        }
    }
    if grids.is_empty() {
        bail!("ffmpeg found no frames");
    }
    Ok(grids)
}

/// Turns a still picture in a format models don't take (HEIC from an iPhone, AVIF, BMP,
/// TIFF) into a PNG. ffmpeg reads them all; only the output format changes.
pub async fn to_png(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let _turn = RUNS.acquire().await.context("waiting for ffmpeg")?;
    let dir = tempfile::tempdir().context("creating a temporary folder")?;
    let input = dir.path().join("input");
    tokio::fs::write(&input, data).await?;
    let output = dir.path().join("picture.png");
    let scale = format!(
        "scale=min({MAX_PNG_SIDE}\\,iw):min({MAX_PNG_SIDE}\\,ih):force_original_aspect_ratio=decrease"
    );
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "2",
        ])
        .args(SAFE_IMAGE_INPUT)
        .arg("-i")
        .arg(&input)
        .args(["-threads", "2", "-vf", &scale, "-frames:v", "1"])
        .arg(&output)
        .stdin(Stdio::null())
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
    tokio::fs::read(&output)
        .await
        .context("reading the converted picture")
}

/// The length of a GIF or video in seconds, from ffprobe.
/// Returns `Ok(None)` when ffprobe finishes without a parseable duration (for example GIFs
/// or invalid headers that ffmpeg will report on), and `Err` when ffprobe times out so we
/// don't spend another full timeout inside ffmpeg.
async fn probe_duration(path: &std::path::Path) -> anyhow::Result<Option<f64>> {
    probe_duration_with_timeout(path, TIMEOUT).await
}

async fn probe_duration_with_timeout(
    path: &std::path::Path,
    timeout: Duration,
) -> anyhow::Result<Option<f64>> {
    let mut command = Command::new("ffprobe");
    command
        .args(["-v", "error"])
        .args(SAFE_INPUT)
        .args(["-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return Ok(None),
        Err(_) => bail!("ffprobe took too long"),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(duration) = text.trim().parse::<f64>() else {
        return Ok(None);
    };
    if !duration.is_finite() || duration <= 0.0 {
        return Ok(None);
    }
    Ok(Some(duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: Layout = Layout {
        cell: 100,
        max_side: 9,
        max_grids: 10,
    };

    #[test]
    fn plans_grids() {
        // 2 s at 3 fps = 6 frames: a 3×2 grid.
        assert_eq!(plan(2.0, VIDEO), (3.0, 3, 2));
        // 0.1 s: still one frame.
        assert_eq!(plan(0.1, VIDEO), (3.0, 1, 1));
        // An hour: 810 frames spread over it, in full 9×9 grids.
        let (fps, columns, rows) = plan(3600.0, VIDEO);
        assert!((fps - 0.225).abs() < 1e-9);
        assert_eq!((columns, rows), (9, 9));
        // Unknown, negative, or non-finite length: treated as 10 s.
        for bad in [0.0, -5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(plan(bad, VIDEO), (3.0, 6, 5), "duration={bad}");
        }
    }

    /// Makes a short test clip with ffmpeg's built-in test pattern.
    async fn test_clip(seconds: u32, extension: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("clip.{extension}"));
        let status = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=10",
            ])
            .args(["-t", &seconds.to_string()])
            .arg(&path)
            .status()
            .await
            .expect("ffmpeg must be installed to run this test");
        assert!(status.success());
        tokio::fs::read(&path).await.unwrap()
    }

    /// A one-frame picture in `extension`'s format (bmp, tiff), from ffmpeg's test pattern.
    async fn test_picture(extension: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("picture.{extension}"));
        let status = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48",
            ])
            .args(["-frames:v", "1"])
            .arg(&path)
            .status()
            .await
            .expect("ffmpeg must be installed to run this test");
        assert!(status.success());
        tokio::fs::read(&path).await.unwrap()
    }

    #[tokio::test]
    async fn converts_pictures_to_png() {
        for extension in ["bmp", "tiff"] {
            let png = to_png(&test_picture(extension).await).await.unwrap();
            assert!(png.starts_with(b"\x89PNG"), "{extension}");
            assert_eq!(png_size(&png), (64, 48), "{extension}");
        }
        assert!(to_png(b"not a picture").await.is_err());
    }

    #[tokio::test]
    async fn to_png_caps_large_images_without_upscaling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.bmp");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=5000x2500",
                "-frames:v",
                "1",
            ])
            .arg(&path)
            .stdin(Stdio::null())
            .status()
            .await
            .expect("ffmpeg must be installed to run this test");
        assert!(status.success());
        let bmp = tokio::fs::read(&path).await.unwrap();
        let png = to_png(&bmp).await.unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        assert_eq!(png_size(&png), (4096, 2048));
    }

    /// Width and height of a PNG, read from its header.
    fn png_size(png: &[u8]) -> (u32, u32) {
        let number = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (number(16), number(20))
    }

    #[tokio::test]
    async fn video_becomes_one_grid() {
        let clip = test_clip(2, "mp4").await;
        let grids = frame_grids(&clip, VIDEO).await.unwrap();
        assert_eq!(grids.len(), 1);
        assert_eq!(png_size(&grids[0]), (300, 200));
    }

    #[tokio::test]
    async fn long_gif_becomes_several_grids() {
        // 4 s at 3 fps = 12 frames: one full 3×3 grid and one with the last 3 frames.
        let clip = test_clip(4, "gif").await;
        let grids = frame_grids(&clip, Layout::for_kind(MediaKind::Gif))
            .await
            .unwrap();
        assert_eq!(grids.len(), 2);
        assert_eq!(png_size(&grids[0]), (1200, 1200));
    }

    #[tokio::test]
    async fn still_gif_becomes_one_grid() {
        // A one-frame GIF used to give "ffmpeg found no frames".
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("still.gif");
        let status = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48",
            ])
            .args(["-frames:v", "1"])
            .arg(&path)
            .status()
            .await
            .expect("ffmpeg must be installed to run this test");
        assert!(status.success());
        let still = tokio::fs::read(&path).await.unwrap();
        let grids = frame_grids(&still, Layout::for_kind(MediaKind::Gif))
            .await
            .unwrap();
        assert_eq!(grids.len(), 1);
        assert_eq!(png_size(&grids[0]), (400, 400));
    }

    #[tokio::test]
    async fn garbage_is_an_error() {
        assert!(frame_grids(b"not a video", VIDEO).await.is_err());
    }

    #[tokio::test]
    async fn webm_and_mov_are_allowed() {
        for extension in ["webm", "mov"] {
            let clip = test_clip(1, extension).await;
            assert!(frame_grids(&clip, VIDEO).await.is_ok(), "{extension}");
        }
    }

    #[tokio::test]
    async fn playlists_are_refused() {
        // An HLS playlist would make ffmpeg fetch the file it names.
        let playlist = b"#EXTM3U\n#EXTINF:1,\nhttp://127.0.0.1:1/x.ts\n#EXT-X-ENDLIST\n";
        let err = frame_grids(playlist, VIDEO).await.unwrap_err().to_string();
        assert!(err.starts_with("ffmpeg failed:"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn ffprobe_timeout_is_propagated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dummy");
        tokio::fs::write(&path, b"not a video").await.unwrap();
        let err = probe_duration_with_timeout(&path, Duration::ZERO)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ffprobe took too long"), "unexpected: {err}");
    }

    #[test]
    fn for_kind_bounded_caps_grids_and_fits_max_side() {
        let vid = Layout::for_kind_bounded(MediaKind::Video, 1, 512);
        assert_eq!(vid.max_grids, 1);
        assert_eq!(vid.max_side, 9);
        assert_eq!(vid.cell, 56);
        assert!(vid.cell * vid.max_side <= 512);

        let gif = Layout::for_kind_bounded(MediaKind::Gif, 2, 512);
        assert_eq!(gif.max_grids, 2);
        assert_eq!(gif.max_side, 3);
        assert_eq!(gif.cell, 170);
        assert!(gif.cell * gif.max_side <= 512);

        // Does not upscale past base cell size or exceed base max_grids.
        let large = Layout::for_kind_bounded(MediaKind::Video, 99, 4096);
        assert_eq!(large, Layout::for_kind(MediaKind::Video));

        // Clamps max_grids >= 1 and cell >= 1 even for tiny/zero bounds.
        let tiny = Layout::for_kind_bounded(MediaKind::Gif, 0, 2);
        assert_eq!(tiny.max_grids, 1);
        assert_eq!(tiny.cell, 1);
    }

    #[tokio::test]
    async fn bounded_layout_produces_single_grid_fitting_max_side() {
        let clip = test_clip(4, "gif").await;
        let layout = Layout::for_kind_bounded(MediaKind::Gif, 1, 512);
        let grids = frame_grids(&clip, layout).await.unwrap();
        assert_eq!(grids.len(), 1);
        let (w, h) = png_size(&grids[0]);
        assert!(w <= 512 && h <= 512, "grid was {w}x{h}");
    }
}
