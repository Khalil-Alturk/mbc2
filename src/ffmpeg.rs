//! Everything that shells out to ffmpeg / ffprobe.

use crate::segments::Range;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A command that does not flash a console window on Windows.
fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdin(Stdio::null());
    cmd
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

/// One decode pass: sample frames for the model and list the shot changes (seconds).
/// Skipped when the same video was already sampled with the same settings.
pub fn extract_frames(
    video: &Path,
    work: &Path,
    fps: u32,
    width: u32,
    scene_threshold: f64,
    duration: f64,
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
    let graph = format!(
        "[0:v]split=2[a][b];[a]fps={fps},scale={width}:-2[frames];\
         [b]scale=320:-2,select='gt(scene,{scene_threshold})',showinfo[shots]"
    );
    let mut cmd = command("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "info", "-y", "-i"])
        .arg(video)
        .args(["-filter_complex", &graph, "-map", "[frames]", "-q:v", "4"])
        .arg(frames_dir.join("f_%06d.jpg"))
        .args(["-map", "[shots]", "-f", "null", "-"]);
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

/// Larger frames for one second, grabbed by seeking (only for borderline seconds).
pub fn hires_frames(video: &Path, work: &Path, second: u32, fps: u32, width: u32) -> Vec<PathBuf> {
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
    let found = list(&folder);
    if !found.is_empty() {
        return found;
    }
    let _ = command("ffmpeg")
        .args(["-v", "error", "-y", "-ss", &second.to_string(), "-t", "1", "-i"])
        .arg(video)
        .args(["-vf", &format!("fps={fps},scale={width}:-2"), "-q:v", "3"])
        .arg(folder.join(format!("{second:06}_%d.jpg")))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    list(&folder)
}

fn select_expr(ranges: &[Range]) -> String {
    ranges.iter().map(|(a, b)| format!("between(t,{a:.3},{b:.3})")).collect::<Vec<_>>().join("+")
}

fn encode_args(cmd: &mut Command, crf: u32, preset: &str) {
    cmd.args(["-c:v", "libx264", "-crf", &crf.to_string(), "-preset", preset, "-pix_fmt", "yuv420p"]);
}

/// Re-encodes the video without the `cut` ranges. Re-encoding keeps the cuts
/// frame-accurate; stream copy can only cut on keyframes.
pub fn render_removed(
    video: &Path,
    output: &Path,
    cut: &[Range],
    info: VideoInfo,
    crf: u32,
    preset: &str,
    progress: &dyn Fn(f32),
) -> Result<(), String> {
    let expr = select_expr(cut);
    let mut graph = format!("[0:v]select='not({expr})',setpts=N/FRAME_RATE/TB[v]");
    if info.has_audio {
        graph.push_str(&format!(";[0:a:0]aselect='not({expr})',asetpts=N/SR/TB[a]"));
    }
    let mut cmd = command("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"]).arg(video).args(["-filter_complex", &graph, "-map", "[v]"]);
    if info.has_audio {
        cmd.args(["-map", "[a]", "-c:a", "aac", "-b:a", "192k"]);
    }
    encode_args(&mut cmd, crf, preset);
    cmd.args(["-movflags", "+faststart"]).arg(output);
    let removed: f64 = cut.iter().map(|(a, b)| b - a).sum();
    run_with_progress(cmd, info.duration - removed, progress).map(|_| ())
}

/// Saves each `cut` range as its own clip in `out_dir`. Returns the files written.
pub fn render_clips(
    video: &Path,
    out_dir: &Path,
    cut: &[Range],
    info: VideoInfo,
    crf: u32,
    preset: &str,
    progress: &dyn Fn(f32),
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut written = Vec::new();
    for (n, (a, b)) in cut.iter().enumerate() {
        let name = out_dir.join(format!("{:03}_{}.mp4", n + 1, crate::segments::hms(*a).replace([':', '.'], "-")));
        let mut cmd = command("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-ss", &format!("{a:.3}"), "-i"])
            .arg(video)
            .args(["-t", &format!("{:.3}", b - a)]);
        encode_args(&mut cmd, crf, preset);
        if info.has_audio {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        } else {
            cmd.arg("-an");
        }
        cmd.arg(&name);
        let done = n as f32;
        let total = cut.len() as f32;
        run_with_progress(cmd, b - a, &|p| progress((done + p) / total))?;
        written.push(name);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_expression_lists_every_range() {
        assert_eq!(select_expr(&[(1.0, 2.5), (10.0, 12.0)]), "between(t,1.000,2.500)+between(t,10.000,12.000)");
    }

    #[test]
    fn frame_paths_are_one_based() {
        let p = frame_path(Path::new("x"), 0, 0, 2);
        assert!(p.ends_with("f_000001.jpg"));
        let p = frame_path(Path::new("x"), 119, 1, 2);
        assert!(p.ends_with("f_000240.jpg"));
    }
}
