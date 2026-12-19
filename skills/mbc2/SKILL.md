---
name: mbc2
description: >-
  Detect and frame-accurately cut or extract unwanted scenes (nudity, NSFW,
  French kisses, gore, smoking, or any custom plain-English criteria) from local
  video files, anime, movies, or TV episodes using mbc2-cli, FFmpeg, and fast AI
  decision models (Jev via OpenRouter/TypeSafe or Google Gemini Decision 2). Use
  when the user asks to censor a video, remove explicit/nudity/kissing scenes,
  make a movie or anime family-friendly, find timestamps of specific visual
  scenes, or extract matching clips from video files.
license: MIT
compatibility: >-
  Requires ffmpeg and ffprobe on PATH and an API key for OpenRouter, Google
  Gemini, or TypeSafe. Prebuilt binaries are available for Windows x86_64,
  macOS arm64, and Linux x86_64; other platforms require Rust 1.80+.
---

# mbc2 — AI Video Censor & Scene Cutter

Use `mbc2-cli` to detect timestamps of unwanted scenes in local video files and
frame-accurately remove them (`<name>.clean.mp4`, original untouched) or extract
them as clips (`<name>.mbc2/clips/`).

## 1. Check prerequisites

1. **FFmpeg:** Verify `ffmpeg` and `ffprobe` are on `PATH`. Stop and ask the
   user to install FFmpeg if either is missing.
2. **Binary (`mbc2-cli`):** Run the helper script for the current OS to locate
   or download the official prebuilt binary (with SHA-256 verification):
   - **Windows (PowerShell):** `& "<skill-dir>/scripts/ensure_mbc2.ps1"`
   - **macOS / Linux:** `bash "<skill-dir>/scripts/ensure_mbc2.sh"`
   - On unsupported architectures (e.g., Intel macOS or Linux arm64), build from
     source: `cargo install --git https://github.com/Khalil-Alturk/mbc2 --bin mbc2-cli`.
3. **API key & provider:** Check which provider key is already configured in the
   environment or saved app settings (`%APPDATA%\mbc2\settings.json` on Windows,
   `~/.config/mbc2/settings.json` on Linux,
   `~/Library/Application Support/mbc2/settings.json` on macOS):

   | Provider (`--provider`) | Default model | Env var | Notes |
   | --- | --- | --- | --- |
   | `openrouter` (default) | `typesafe/jev-1.16` | `OPENROUTER_API_KEY` | Tuned default; ~$0.07 per 24-min 1080p episode |
   | `gemini` | `gemini-decision-2` | `GEMINI_API_KEY` | Hybrid video pre-screening on by default (~85% cheaper, ~$0.02/24-min ep); free tier ~50k tokens/min; safety filter may refuse non-nudity frames (e.g. blood) |
   | `typesafe` | `jev-latest` | `TYPESAFE_API_KEY` | Direct TypeSafe API |

   If no key is available, ask the user for one (use a secret-request tool if
   your environment provides one). Prefer passing keys via environment variables
   rather than `--key` so keys do not appear in shell history. Never print or
   commit API keys.

## 2. Standard workflow (Detect -> Review -> Cut)

Prefer a two-step flow unless the user explicitly asks to cut straight away or
only wants timestamps.

### Step A — Prepare criteria

- Default rules flag `nudity` and `french_kiss` (excluding shirtless men,
  swimwear, and underwear) with `context: "Consecutive frames from an animated show:"`.
- If the user wants **different rules** (e.g. blood, smoking, jump scares) or is
  processing **live-action footage**, inspect or export the defaults first:
  ```bash
  mbc2-cli --print-default-criteria > criteria.json
  ```
- Read [references/criteria-and-report.md](references/criteria-and-report.md)
  before writing a custom `criteria.json` (covers validation constraints,
  writing effective exclusions, and threshold tuning).

### Step B — Detect timestamps (`--detect-only`)

```bash
mbc2-cli --detect-only [--provider openrouter|gemini|typesafe] [--criteria criteria.json] <video1> [video2 ...]
```

This writes `<stem>.mbc2/report.json` next to each video and caches per-second
scores so changing thresholds or cutting options later costs $0.

### Step C — Review results

Read `<stem>.mbc2/report.json` and summarize to the user:
- Flagged segments (`start_time` – `end_time`, duration, `reasons`, `max_scores`)
- Any `seconds_refused_or_blocked` (model/safety-filter refusals are flagged
  conservatively and frequently include false positives such as blood)
- `cost_usd` and `seconds_failed` (if `seconds_failed` is non-empty, re-run
  `--detect-only` to retry only the failed seconds before cutting)

If the user asks to verify borderline hits (typically scores `0.30`–`0.50` or
`refused`/`blocked`), either inspect the sampled JPEGs listed in
`segments[].frames[].path` or ask the user which segments to keep/drop.

### Step D — Cut or extract (`--cut-only`)

If any false-positive segment should be kept, remove it from `segments` in
`<stem>.mbc2/report.json` (or adjust `start`/`end` in seconds), then run:

```bash
# Remove flagged segments -> writes <stem>.clean.mp4 (original untouched)
mbc2-cli --cut-only [-o custom_out.mp4] <video>

# Or extract each flagged segment into <stem>.mbc2/clips/ instead of deleting it
mbc2-cli --cut-only --extract [-o clips_dir] <video>
```

For unattended batch processing when the user explicitly wants immediate cutting
without review, omit `--detect-only` and pass all video files at once:
```bash
mbc2-cli [--provider openrouter] [--criteria criteria.json] ep01.mkv ep02.mkv ep03.mkv
```

## 3. Verify output

Before reporting completion:
1. Confirm exit code `0` and `seconds_failed: []` in `report.json`.
2. Confirm the expected output file (`<stem>.clean.mp4` or clips folder) exists
   and is non-empty.
3. Report the cut/extracted timestamps, duration before vs. after, output path,
   and total API cost. Do not leave sensitive flagged frames inside any git repo.

## 4. Quick CLI reference

| Flag | Purpose |
| --- | --- |
| `--provider <openrouter\|gemini\|typesafe>` | Select provider |
| `--model <name>` | Override default model |
| `--criteria <path.json>` | Use custom rules/thresholds/sampling file |
| `--detect-only` | Score video and write `report.json` without cutting |
| `--cut-only` | Skip detection and cut segments from existing `report.json` |
| `--extract` | Save flagged segments as separate clips instead of removing them |
| `-o, --output <path>` | Custom output file or clips folder (single video only) |
| `--workers <n>` | Parallel API requests (defaults: 12 OpenRouter/TypeSafe, 4 Gemini) |
| `--threads <n>` | Max CPU threads per FFmpeg process (`0` = auto, half of logical cores; runs at `BelowNormal` / `nice` priority) |
| `--crf <n>` | Output quality (lower = higher quality / larger file) |
| `--cpu-only` | Disable auto GPU encoding (`h264_nvenc`/`qsv`/`amf`/`videotoolbox`) and force `libx264` on CPU |
| `--no-prescreen` | Disable Hybrid Gemini video pre-screening and check every second directly |
| `--print-default-criteria` | Print built-in `criteria.json` to stdout and exit |

## 5. Known limits

- **2 fps sampling:** Shots visible for less than ~0.5 s can be missed (increase
  `sampling.frames_per_second` in `criteria.json` if needed; higher cost).
- **Variable frame rate (VFR):** `mbc2-cli` assumes constant frame rate when
  cutting. Convert VFR footage first: `ffmpeg -i in.mp4 -fps_mode cfr out.mp4`.
- **Streams:** Keeps only the first audio track and drops separate subtitle
  tracks (burned-in subtitles are preserved).
- **Re-encoding time:** Frame-accurate cutting auto-detects a hardware GPU
  encoder (`h264_nvenc`, `h264_qsv`, `h264_amf`, or `h264_videotoolbox`) with
  automatic `libx264` CPU fallback (`--cpu-only` forces CPU). FFmpeg runs at
  low OS priority (`BelowNormal` / `nice`) with half of logical CPU cores by
  default (`--threads <n>`).
