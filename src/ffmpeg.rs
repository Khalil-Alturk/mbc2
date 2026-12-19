//! Everything that shells out to ffmpeg / ffprobe.

use crate::segments::Range;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

/// Serializes concurrent high-res frame grabs during Pass 2 so parallel worker
/// threads never spawn multiple ffmpeg processes at the same time.
static HIRES_LOCK: Mutex<()> = Mutex::new(());

/// Default ffmpeg thread budget for a machine with `cores` logical CPUs:
/// half the available cores (at least 1) so the desktop stays responsive.
pub fn default_threads_for(cores: usize) -> usize {
    (cores / 2).max(1)
}

/// Default ffmpeg thread budget for this machine.
pub fn default_threads() -> usize {
    let cores = std::thread::available_parallelism().map(usize::from).unwrap_or(2);
    default_threads_for(cores)
}

/// Resolves a configured thread count (0 = automatic) to a positive thread count.
/// Never returns 0, because `-threads 0` tells ffmpeg to saturate every logical core.
pub fn resolve_threads(configured: usize) -> usize {
    if configured == 0 {
        default_threads()
    } else {
        configured
    }
}

/// Per-stage thread cap for multi-stage ffmpeg pipelines (decode + filter + encode)
/// that run concurrently inside a single ffmpeg process.
fn stage_threads(threads: usize) -> usize {
    (threads / 2).max(1)
}

/// A command that does not flash a console window on Windows.
fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

#[cfg(unix)]
fn nice_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("nice")
            .args(["-n", "10", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// An `ffmpeg` command spawned at low OS priority so encoding/decoding yields
/// to interactive desktop applications.
fn ffmpeg_command() -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("ffmpeg");
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        cmd.stdin(Stdio::null());
        cmd
    }
    #[cfg(unix)]
    {
        let mut cmd = if nice_available() {
            let mut c = Command::new("nice");
            c.args(["-n", "10", "ffmpeg"]);
            c
        } else {
            Command::new("ffmpeg")
        };
        cmd.stdin(Stdio::null());
        cmd
    }
    #[cfg(not(any(windows, unix)))]
    {
        command("ffmpeg")
    }
}

pub fn check_installed() -> Result<(), String> {
    for tool in ["ffmpeg", "ffprobe"] {
        let found = command(tool).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status();
        if !matches!(found, Ok(s) if s.success()) {
            return Err(format!("{tool} was not found. Install ffmpeg and make sure it is on your PATH."));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct VideoInfo {
    pub duration: f64,
    pub has_audio: bool,
}

pub fn probe(video: &Path) -> Result<VideoInfo, String> {
    let out = command("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration:stream=codec_type", "-of", "json"])
        .arg(video)
        .output()
        .map_err(|e| format!("ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffprobe could not read {}", video.display()));
    }
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let kinds: Vec<&str> = data["streams"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s["codec_type"].as_str()).collect())
        .unwrap_or_default();
    if !kinds.contains(&"video") {
        return Err(format!("No video stream in {}", video.display()));
    }
    let duration = data["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
        .ok_or("ffprobe did not report a duration")?;
    Ok(VideoInfo { duration, has_audio: kinds.contains(&"audio") })
}

/// Runs ffmpeg with `-progress`, reporting 0..1 against `total` seconds. Returns stderr.
fn run_with_progress(mut cmd: Command, total: f64, progress: &dyn Fn(f32)) -> Result<String, String> {
    cmd.args(["-progress", "pipe:1", "-nostats"]);
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("ffmpeg: {e}"))?;
    let mut stderr = child.stderr.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        text.push_str(&String::from_utf8_lossy(&bytes));
        text
    });
    for line in BufReader::new(child.stdout.take().expect("piped")).lines().map_while(Result::ok) {
        if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
            if total > 0.0 {
                progress((us / 1e6 / total).clamp(0.0, 1.0) as f32);
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let log = reader.join().unwrap_or_default();
    if status.success() {
        Ok(log)
    } else {
        let tail: String = log.chars().rev().take(1500).collect::<String>().chars().rev().collect();
        Err(format!("ffmpeg failed:\n{tail}"))
    }
}

/// Path of the sampled frame `index` (0-based) of `second`.
pub fn frame_path(frames_dir: &Path, second: u32, index: u32, fps: u32) -> PathBuf {
    frames_dir.join(format!("f_{:06}.jpg", second * fps + index + 1))
}

fn extract_frames_cmd(
    video: &Path,
    frames_dir: &Path,
    fps: u32,
    width: u32,
    scene_threshold: f64,
    threads: usize,
) -> Command {
    let t = stage_threads(resolve_threads(threads)).to_string();
    let graph = format!(
        "[0:v]split=2[a][b];[a]fps={fps},scale={width}:-2[frames];\
         [b]scale=320:-2,select='gt(scene,{scene_threshold})',showinfo[shots]"
    );
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "info", "-y"])
        .args(["-filter_threads", &t, "-filter_complex_threads", &t])
        .args(["-threads", &t, "-i"])
        .arg(video)
        .args(["-filter_complex", &graph, "-map", "[frames]", "-q:v", "4", "-threads", &t])
        .arg(frames_dir.join("f_%06d.jpg"))
        .args(["-map", "[shots]", "-f", "null", "-"]);
    cmd
}

/// One decode pass: sample frames for the model and list the shot changes (seconds).
/// Skipped when the same video was already sampled with the same settings.
#[allow(clippy::too_many_arguments)]
pub fn extract_frames(
    video: &Path,
    work: &Path,
    fps: u32,
    width: u32,
    scene_threshold: f64,
    duration: f64,
    threads: usize,
    progress: &dyn Fn(f32),
) -> Result<Vec<f64>, String> {
    let frames_dir = work.join("frames");
    let shots_file = work.join("shots.json");
    let marker = work.join("frames.json");
    let meta = std::fs::metadata(video).map_err(|e| e.to_string())?;
    let stamp = serde_json::json!({ "fps": fps, "width": width, "scene": scene_threshold, "size": meta.len() });
    let cached = std::fs::read_to_string(&marker).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    if cached.as_ref() == Some(&stamp) {
        if let Some(shots) = std::fs::read_to_string(&shots_file).ok().and_then(|t| serde_json::from_str(&t).ok()) {
            return Ok(shots);
        }
    }
    let _ = std::fs::remove_dir_all(&frames_dir);
    std::fs::create_dir_all(&frames_dir).map_err(|e| e.to_string())?;
    let cmd = extract_frames_cmd(video, &frames_dir, fps, width, scene_threshold, threads);
    let log = run_with_progress(cmd, duration, progress)?;
    let mut shots: Vec<f64> = log
        .lines()
        .filter(|l| l.contains("Parsed_showinfo"))
        .filter_map(|l| l.split("pts_time:").nth(1))
        .filter_map(|rest| rest.split_whitespace().next()?.parse::<f64>().ok())
        .collect();
    shots.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    std::fs::write(&shots_file, serde_json::to_string(&shots).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::write(&marker, stamp.to_string()).map_err(|e| e.to_string())?;
    Ok(shots)
}

fn hires_frames_cmd(video: &Path, folder: &Path, second: u32, fps: u32, width: u32, threads: usize) -> Command {
    let t = stage_threads(resolve_threads(threads)).to_string();
    let mut cmd = ffmpeg_command();
    cmd.args(["-v", "error", "-y", "-filter_threads", &t, "-threads", &t])
        .args(["-ss", &second.to_string(), "-t", "1", "-i"])
        .arg(video)
        .args(["-vf", &format!("fps={fps},scale={width}:-2"), "-q:v", "3", "-threads", &t])
        .arg(folder.join(format!("{second:06}_%d.jpg")));
    cmd
}

/// Larger frames for one second, grabbed by seeking (only for borderline seconds).
/// Serialized internally so parallel detection workers never run multiple ffmpeg
/// processes concurrently.
pub fn hires_frames(video: &Path, work: &Path, second: u32, fps: u32, width: u32, threads: usize) -> Vec<PathBuf> {
    let folder = work.join("recheck");
    let _ = std::fs::create_dir_all(&folder);
    let list = |folder: &Path| -> Vec<PathBuf> {
        let prefix = format!("{second:06}_");
        let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
            .map(|rd| {
                rd.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix)))
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    };
    let _guard = HIRES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let found = list(&folder);
    if !found.is_empty() {
        return found;
    }
    let _ = hires_frames_cmd(video, &folder, second, fps, width, threads)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    list(&folder)
}

/// Tolerance (seconds) subtracted from cut boundaries so ±1ms rounding from
/// `showinfo` / `report.json` / `{:.3}` never leaves a 1-frame flash at shot cuts
/// (safe for any frame rate up to 240 fps).
const CUT_BOUNDARY_EPS: f64 = 0.002;

fn select_expr(ranges: &[Range]) -> String {
    ranges
        .iter()
        .map(|(a, b)| {
            let lo = (a - CUT_BOUNDARY_EPS).max(0.0);
            let hi = (b - CUT_BOUNDARY_EPS).max(0.0);
            format!("gte(t,{lo:.3})*lt(t,{hi:.3})")
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Hardware H.264 encoder candidates in priority order for this OS.
fn hw_encoder_candidates() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &["h264_videotoolbox"]
    }
    #[cfg(not(target_os = "macos"))]
    {
        &["h264_nvenc", "h264_qsv", "h264_amf"]
    }
}

/// Probes hardware H.264 encoders with a 1-frame null encode and caches the first working one.
pub fn detect_hw_encoder() -> Option<&'static str> {
    static DETECTED: OnceLock<Option<&'static str>> = OnceLock::new();
    *DETECTED.get_or_init(|| {
        hw_encoder_candidates().iter().copied().find(|&enc| {
            ffmpeg_command()
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=black:s=256x256:d=0.04",
                    "-frames:v",
                    "1",
                    "-c:v",
                    enc,
                    "-f",
                    "null",
                    "-",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    })
}

/// Returns the video encoder name that will be used for rendering.
pub fn active_encoder(use_gpu: bool) -> &'static str {
    if use_gpu {
        detect_hw_encoder().unwrap_or("libx264")
    } else {
        "libx264"
    }
}

fn encode_args_for(cmd: &mut Command, encoder: &str, crf: u32, preset: &str, threads: usize) {
    let crf_s = crf.to_string();
    match encoder {
        "h264_nvenc" => {
            cmd.args(["-c:v", "h264_nvenc", "-preset", "p4", "-cq", &crf_s, "-rc", "vbr", "-pix_fmt", "yuv420p"]);
        }
        "h264_qsv" => {
            cmd.args(["-c:v", "h264_qsv", "-global_quality", &crf_s, "-pix_fmt", "yuv420p"]);
        }
        "h264_amf" => {
            cmd.args([
                "-c:v",
                "h264_amf",
                "-quality",
                "balanced",
                "-rc",
                "cqp",
                "-qp_i",
                &crf_s,
                "-qp_p",
                &crf_s,
                "-pix_fmt",
                "yuv420p",
            ]);
        }
        "h264_videotoolbox" => {
            cmd.args(["-c:v", "h264_videotoolbox", "-q:v", "65", "-pix_fmt", "yuv420p"]);
        }
        _ => {
            cmd.args([
                "-c:v",
                "libx264",
                "-crf",
                &crf_s,
                "-preset",
                preset,
                "-pix_fmt",
                "yuv420p",
                "-threads",
                &threads.to_string(),
            ]);
        }
    }
}

fn encode_args(cmd: &mut Command, crf: u32, preset: &str, threads: usize, use_gpu: bool) {
    encode_args_for(cmd, active_encoder(use_gpu), crf, preset, threads);
}

#[allow(clippy::too_many_arguments)]
fn render_removed_cmd(
    video: &Path,
    output: &Path,
    cut: &[Range],
    info: VideoInfo,
    crf: u32,
    preset: &str,
    threads: usize,
    use_gpu: bool,
) -> Command {
    let enc_t = resolve_threads(threads);
    let aux_t = stage_threads(enc_t).to_string();
    let expr = select_expr(cut);
    let mut graph = format!("[0:v]select='not({expr})',setpts=N/FRAME_RATE/TB[v]");
    if info.has_audio {
        graph.push_str(&format!(";[0:a:0]aselect='not({expr})',asetpts=N/SR/TB[a]"));
    }
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-filter_threads", &aux_t, "-filter_complex_threads", &aux_t])
        .args(["-threads", &aux_t, "-i"])
        .arg(video)
        .args(["-filter_complex", &graph, "-map", "[v]"]);
    if info.has_audio {
        cmd.args(["-map", "[a]", "-c:a", "aac", "-b:a", "192k"]);
    }
    encode_args(&mut cmd, crf, preset, enc_t, use_gpu);
    cmd.args(["-movflags", "+faststart"]).arg(output);
    cmd
}

/// Re-encodes the video without the `cut` ranges. Re-encoding keeps the cuts
/// frame-accurate; stream copy can only cut on keyframes.
#[allow(clippy::too_many_arguments)]
pub fn render_removed(
    video: &Path,
    output: &Path,
    cut: &[Range],
    info: VideoInfo,
    crf: u32,
    preset: &str,
    threads: usize,
    use_gpu: bool,
    progress: &dyn Fn(f32),
) -> Result<(), String> {
    let cmd = render_removed_cmd(video, output, cut, info, crf, preset, threads, use_gpu);
    let removed: f64 = cut.iter().map(|(a, b)| b - a).sum();
    run_with_progress(cmd, info.duration - removed, progress).map(|_| ())
}

#[allow(clippy::too_many_arguments)]
fn render_clip_cmd(
    video: &Path,
    output: &Path,
    start: f64,
    duration: f64,
    info: VideoInfo,
    crf: u32,
    preset: &str,
    threads: usize,
    use_gpu: bool,
) -> Command {
    let enc_t = resolve_threads(threads);
    let aux_t = stage_threads(enc_t).to_string();
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-filter_threads", &aux_t, "-threads", &aux_t])
        .args(["-ss", &format!("{start:.3}"), "-i"])
        .arg(video)
        .args(["-t", &format!("{duration:.3}")]);
    encode_args(&mut cmd, crf, preset, enc_t, use_gpu);
    if info.has_audio {
        cmd.args(["-c:a", "aac", "-b:a", "192k"]);
    } else {
        cmd.arg("-an");
    }
    cmd.arg(output);
    cmd
}

/// Saves each `cut` range as its own clip in `out_dir`. Returns the files written.
#[allow(clippy::too_many_arguments)]
pub fn render_clips(
    video: &Path,
    out_dir: &Path,
    cut: &[Range],
    info: VideoInfo,
    crf: u32,
    preset: &str,
    threads: usize,
    use_gpu: bool,
    progress: &dyn Fn(f32),
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut written = Vec::new();
    for (n, (a, b)) in cut.iter().enumerate() {
        let name = out_dir.join(format!("{:03}_{}.mp4", n + 1, crate::segments::hms(*a).replace([':', '.'], "-")));
        let cmd = render_clip_cmd(video, &name, *a, b - a, info, crf, preset, threads, use_gpu);
        let done = n as f32;
        let total = cut.len() as f32;
        run_with_progress(cmd, b - a, &|p| progress((done + p) / total))?;
        written.push(name);
    }
    Ok(written)
}

fn make_prescreen_proxy_cmd(video: &Path, out: &Path, threads: usize) -> Command {
    let enc_t = resolve_threads(threads);
    let aux_t = stage_threads(enc_t).to_string();
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-filter_threads", &aux_t, "-threads", &aux_t, "-i"])
        .arg(video)
        .args([
            "-vf",
            "fps=1,scale=-2:360",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "30",
            "-g",
            "5",
            "-pix_fmt",
            "yuv420p",
            "-threads",
            &enc_t.to_string(),
            "-movflags",
            "+faststart",
        ])
        .arg(out);
    cmd
}

/// Encodes a lightweight 1fps 360p silent proxy MP4 for fast video pre-screening.
/// Skipped when `out` already exists and is non-empty.
pub fn make_prescreen_proxy(
    video: &Path,
    out: &Path,
    threads: usize,
    on_progress: &dyn Fn(f32),
) -> Result<(), String> {
    if std::fs::metadata(out).is_ok_and(|m| m.len() > 0) {
        on_progress(1.0);
        return Ok(());
    }
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let duration = probe(video).map(|i| i.duration).unwrap_or(0.0);
    let cmd = make_prescreen_proxy_cmd(video, out, threads);
    if let Err(err) = run_with_progress(cmd, duration, on_progress) {
        let _ = std::fs::remove_file(out);
        return Err(err);
    }
    Ok(())
}

fn slice_proxy_chunk_cmd(proxy: &Path, start: f64, duration: f64, out: &Path) -> Command {
    let mut cmd = ffmpeg_command();
    cmd.args([
        "-y",
        "-v",
        "error",
        "-ss",
        &format!("{start:.3}"),
        "-t",
        &format!("{duration:.3}"),
        "-i",
    ])
    .arg(proxy)
    .args(["-c", "copy", "-movflags", "+faststart"])
    .arg(out);
    cmd
}

/// Stream-copies `[start, start + duration]` from a pre-screen proxy MP4.
pub fn slice_proxy_chunk(proxy: &Path, start: f64, duration: f64, out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let output = slice_proxy_chunk_cmd(proxy, start, duration, out)
        .output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("ffmpeg slice failed:\n{stderr}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_expression_lists_every_range() {
        assert_eq!(
            select_expr(&[(0.0, 2.5), (10.0, 12.0)]),
            "gte(t,0.000)*lt(t,2.498)+gte(t,9.998)*lt(t,11.998)"
        );
    }

    #[test]
    fn frame_paths_are_one_based() {
        let p = frame_path(Path::new("x"), 0, 0, 2);
        assert!(p.ends_with("f_000001.jpg"));
        let p = frame_path(Path::new("x"), 119, 1, 2);
        assert!(p.ends_with("f_000240.jpg"));
    }

    #[test]
    fn default_threads_leaves_half_the_machine_free() {
        assert_eq!(default_threads_for(0), 1);
        assert_eq!(default_threads_for(1), 1);
        assert_eq!(default_threads_for(2), 1);
        assert_eq!(default_threads_for(3), 1);
        assert_eq!(default_threads_for(4), 2);
        assert_eq!(default_threads_for(6), 3);
        assert_eq!(default_threads_for(8), 4);
        assert_eq!(default_threads_for(12), 6);
        assert_eq!(default_threads_for(16), 8);
    }

    #[test]
    fn resolve_threads_never_returns_zero() {
        assert!(resolve_threads(0) >= 1);
        assert_eq!(resolve_threads(0), default_threads());
        assert_eq!(resolve_threads(1), 1);
        assert_eq!(resolve_threads(4), 4);
    }

    fn args_vec(cmd: &Command) -> Vec<String> {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn flag_values(args: &[String], flag: &str) -> Vec<String> {
        args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].clone()).collect()
    }

    #[test]
    fn every_ffmpeg_command_caps_decoder_filter_and_encoder_threads() {
        let video = Path::new("in.mp4");
        let info = VideoInfo { duration: 60.0, has_audio: true };

        // extract_frames: threads=6 -> stage=3 for decoder, filter_threads, filter_complex_threads, mjpeg output
        let ext = args_vec(&extract_frames_cmd(video, Path::new("frames"), 2, 768, 0.3, 6));
        assert_eq!(flag_values(&ext, "-threads"), vec!["3", "3"]);
        assert_eq!(flag_values(&ext, "-filter_threads"), vec!["3"]);
        assert_eq!(flag_values(&ext, "-filter_complex_threads"), vec!["3"]);

        // hires_frames: threads=6 -> stage=3 for decoder, filter_threads, output
        let hi = args_vec(&hires_frames_cmd(video, Path::new("recheck"), 12, 2, 1280, 6));
        assert_eq!(flag_values(&hi, "-threads"), vec!["3", "3"]);
        assert_eq!(flag_values(&hi, "-filter_threads"), vec!["3"]);

        // render_removed: threads=6 -> aux=3 for decoder/filters, enc=6 for libx264
        let rem = args_vec(&render_removed_cmd(video, Path::new("out.mp4"), &[(1.0, 2.0)], info, 20, "fast", 6, false));
        assert_eq!(flag_values(&rem, "-threads"), vec!["3", "6"]);
        assert_eq!(flag_values(&rem, "-filter_threads"), vec!["3"]);
        assert_eq!(flag_values(&rem, "-filter_complex_threads"), vec!["3"]);

        // render_clips: threads=4 -> aux=2 for decoder/filters, enc=4 for libx264
        let clip = args_vec(&render_clip_cmd(video, Path::new("clip.mp4"), 1.0, 2.0, info, 20, "fast", 4, false));
        assert_eq!(flag_values(&clip, "-threads"), vec!["2", "4"]);
        assert_eq!(flag_values(&clip, "-filter_threads"), vec!["2"]);

        // threads=0 resolves automatically and never emits "-threads 0"
        let auto = args_vec(&render_removed_cmd(video, Path::new("out.mp4"), &[(1.0, 2.0)], info, 20, "fast", 0, false));
        assert!(flag_values(&auto, "-threads").iter().all(|v| v != "0"));
        assert!(flag_values(&auto, "-filter_threads").iter().all(|v| v != "0"));
        assert!(flag_values(&auto, "-filter_complex_threads").iter().all(|v| v != "0"));

        // make_prescreen_proxy: threads=6 -> aux=3 for decoder/filters, enc=6 for libx264
        let proxy = args_vec(&make_prescreen_proxy_cmd(video, Path::new("proxy.mp4"), 6));
        assert_eq!(flag_values(&proxy, "-threads"), vec!["3", "6"]);
        assert_eq!(flag_values(&proxy, "-filter_threads"), vec!["3"]);
    }

    #[test]
    fn encode_args_formats_each_encoder_correctly() {
        let mut cmd = Command::new("ffmpeg");
        encode_args_for(&mut cmd, "h264_nvenc", 20, "fast", 4);
        assert_eq!(
            args_vec(&cmd),
            vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "20", "-rc", "vbr", "-pix_fmt", "yuv420p"]
        );

        let mut cmd = Command::new("ffmpeg");
        encode_args_for(&mut cmd, "h264_qsv", 20, "fast", 4);
        assert_eq!(args_vec(&cmd), vec!["-c:v", "h264_qsv", "-global_quality", "20", "-pix_fmt", "yuv420p"]);

        let mut cmd = Command::new("ffmpeg");
        encode_args_for(&mut cmd, "h264_amf", 20, "fast", 4);
        assert_eq!(
            args_vec(&cmd),
            vec![
                "-c:v", "h264_amf", "-quality", "balanced", "-rc", "cqp", "-qp_i", "20", "-qp_p", "20", "-pix_fmt",
                "yuv420p"
            ]
        );

        let mut cmd = Command::new("ffmpeg");
        encode_args_for(&mut cmd, "h264_videotoolbox", 20, "fast", 4);
        assert_eq!(args_vec(&cmd), vec!["-c:v", "h264_videotoolbox", "-q:v", "65", "-pix_fmt", "yuv420p"]);

        let mut cmd = Command::new("ffmpeg");
        encode_args_for(&mut cmd, "libx264", 20, "fast", 4);
        assert_eq!(
            args_vec(&cmd),
            vec!["-c:v", "libx264", "-crf", "20", "-preset", "fast", "-pix_fmt", "yuv420p", "-threads", "4"]
        );
    }

    #[test]
    fn active_encoder_respects_cpu_flag() {
        assert_eq!(active_encoder(false), "libx264");
    }

    #[test]
    fn prescreen_and_slice_commands_use_expected_flags() {
        let proxy = args_vec(&make_prescreen_proxy_cmd(Path::new("in.mp4"), Path::new("proxy.mp4"), 4));
        assert_eq!(flag_values(&proxy, "-vf"), vec!["fps=1,scale=-2:360"]);
        assert!(proxy.contains(&"-an".to_string()));
        assert_eq!(flag_values(&proxy, "-c:v"), vec!["libx264"]);
        assert_eq!(flag_values(&proxy, "-preset"), vec!["ultrafast"]);
        assert_eq!(flag_values(&proxy, "-crf"), vec!["30"]);
        assert_eq!(flag_values(&proxy, "-g"), vec!["5"]);
        assert_eq!(flag_values(&proxy, "-pix_fmt"), vec!["yuv420p"]);

        let slice = args_vec(&slice_proxy_chunk_cmd(Path::new("proxy.mp4"), 120.5, 60.0, Path::new("chunk.mp4")));
        assert_eq!(flag_values(&slice, "-ss"), vec!["120.500"]);
        assert_eq!(flag_values(&slice, "-t"), vec!["60.000"]);
        assert_eq!(flag_values(&slice, "-c"), vec!["copy"]);
        assert_eq!(flag_values(&slice, "-movflags"), vec!["+faststart"]);
    }
}
