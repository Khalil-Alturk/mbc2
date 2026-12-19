# mbc2 — AI Video Censor & Auto-Cutter

[![Latest Release](https://img.shields.io/github/v/release/Khalil-Alturk/mbc2?style=flat-square)](https://github.com/Khalil-Alturk/mbc2/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/Rust-GUI%20%2B%20CLI-orange.svg?style=flat-square)](Cargo.toml)
[![Release Build](https://img.shields.io/github/actions/workflow/status/Khalil-Alturk/mbc2/release.yml?style=flat-square&label=release%20build)](https://github.com/Khalil-Alturk/mbc2/actions/workflows/release.yml)

**Automatically detect and cut nudity, NSFW scenes, French kisses, or any custom unwanted shots from movies, anime, and TV shows — for about $0.07 per episode.**

An open-source, self-hosted desktop app (GUI + CLI) written in **Rust** using **FFmpeg** and fast AI decision models (**Jev** via OpenRouter/TypeSafe or **Google Gemini Decision 2**). A local, open-source alternative to cloud filtering services like VidAngel — make any local MP4/MKV video family-friendly without manually scrubbing through timelines.

- **Plain-English criteria:** Defaults flag **nudity** and **French kisses** (ignoring shirtless men, swimwear, and underwear). Edit them or add your own rules (smoking, blood, gore, jump scares, etc.).
- **Review first or auto-cut:** Inspect flagged frames before cutting, or run unattended in batch mode across a whole season.
- **Frame-accurate & non-destructive:** Snaps cuts to shot boundaries with FFmpeg and writes `<name>.clean.mp4` — your original file is never touched.
- **Fast & cheap:** ~**$0.07** for a 24-minute 1080p episode using Jev on OpenRouter, or ~**$0.02** with **Hybrid Gemini video pre-screening** (~85% cheaper); cached scores let you tweak thresholds for free.
- **GPU-accelerated & CPU-friendly:** Automatically uses hardware H.264 encoding (`h264_nvenc`, `h264_qsv`, `h264_amf`, or `h264_videotoolbox`) with automatic `libx264` CPU fallback, and runs FFmpeg at low OS priority (`BelowNormal` / `nice`) with half your CPU cores by default.

[العربية (Arabic README)](README.ar.md)

![The mbc2 desktop window](docs/screenshot.png)

> An independent open-source project. Not affiliated with, or endorsed by, any
> broadcaster or TV channel.

## Download

Grab the prebuilt binaries for **Windows**, **macOS**, or **Linux** from the [**Latest Release**](https://github.com/Khalil-Alturk/mbc2/releases/latest) — no Rust toolchain required.

Each archive contains both programs:

| Program | What it is |
| --- | --- |
| `mbc2` | Desktop window (GUI) |
| `mbc2-cli` | Command-line tool for terminals and batch scripts |

## Use as an AI Agent Skill

`mbc2` ships with an open [Agent Skill](skills/mbc2/SKILL.md) compatible with **Claude Code**, **Codex**, **Cursor**, **Antigravity**, **Gemini CLI**, **OpenCode**, and any [agentskills.io](https://agentskills.io)-compatible agent:

```bash
npx skills add Khalil-Alturk/mbc2
```

Once installed, ask your agent naturally — e.g., *"Scan `episode02.mp4` for nudity and cut out the flagged shots"* or *"Find all smoking scenes in `movie.mkv` and extract them as clips."* The skill includes cross-platform scripts that automatically download and SHA-256-verify the latest `mbc2-cli` binary.

## What you need

- **ffmpeg** (with `ffprobe`) on your `PATH`.
- **An API key** from one of the three supported providers (see [Providers](#providers)).

## Build from source

Requires **Rust 1.80+** (<https://rustup.rs>):

```bash
git clone https://github.com/Khalil-Alturk/mbc2
cd mbc2
cargo build --release
```

This produces `mbc2` and `mbc2-cli` in `target/release/`.

On Linux the window needs the usual desktop libraries (X11 or Wayland, OpenGL, and `xdg-desktop-portal` for the file dialog).

## Using the window

1. **Model.** Pick a provider and paste its API key. The key is saved for next
   time.
2. **Videos.** Press *Add videos…* or drop files on the window. You can add as
   many as you like; they are processed one after another.
3. **Options.**
   - *Show me the frames first* (default): after detection, each video opens a
     review screen with the flagged frames. Untick any segment you want to
     keep, then press *Cut*.
   - *Cut right away*: no review; every flagged segment is cut as soon as
     detection finishes.
   - *Remove them* writes `<name>.clean.mp4` next to the original. *Save them
     as clips* writes each flagged shot to `<name>.mbc2/clips/` instead.
4. Press **Start**.

The original video is never changed or deleted.

Everything else the app produces for a video goes in `<name>.mbc2/` next to
it: the sampled frames, the model's score for every second (so a second run
doesn't pay twice) and `report.json` with the segments and scores.

## Providers

| Provider | Model | Key | Status |
| --- | --- | --- | --- |
| OpenRouter | Jev (`typesafe/jev-1.16`) | [openrouter.ai/settings/keys](https://openrouter.ai/settings/keys) | Tested end to end. The defaults were tuned on this one. |
| Google Gemini | Gemini Decision 2 (`gemini-decision-2`) | [aistudio.google.com/api-keys](https://aistudio.google.com/api-keys) | Tested for detection. |
| TypeSafe | Jev (`jev-latest`) | [console.typesafe.ai](https://console.typesafe.ai/) | **Not tested with a real key.** Written from TypeSafe's API docs. |

Things worth knowing:

- **Gemini's safety filter refuses some frames** instead of scoring them, and
  not only nudity (it has refused blood, for example). mbc2 flags a refused
  second rather than treating it as clean, so check those in the review screen.
- **Hybrid Gemini video pre-screening (on by default):** For videos longer than
  2 minutes on Gemini, mbc2 first scans low-res 4-minute video chunks and binary-refines
  only flagged regions down to ~30s before running per-second frame scoring — cutting
  Gemini API cost by ~85% (disable with `--no-prescreen` or the GUI checkbox).
- **Gemini's free tier** allows about 50,000 tokens a minute, which is roughly
  one minute of video per minute. mbc2 waits and retries when it hits the limit.
- Instead of saving a key in the app you can set `OPENROUTER_API_KEY`,
  `GEMINI_API_KEY` or `TYPESAFE_API_KEY`.

## Changing the criteria

Press *Edit criteria…*. Each rule has:

- **A statement**: a sentence that is true when the shot should be cut. Say
  what counts and what does not; the exclusions matter as much as the rule.
- **A threshold**: the probability (0 to 1) at which a second is flagged.
  Lower it to cut more, raise it to cut less.
- **A checkbox** to switch it off without deleting it.

Add as many rules as you like (`smoking`, `blood`, ...). All rules are asked
about the same frames in one request, so extra rules cost little.

The line *"The model is told it is looking at"* gives the model context. Change
`an animated show` if your videos are live action.

Changing a statement, the provider or the model makes the next run check the
video again. Changing only a threshold or the cutting options reuses the saved
scores, so it is free.

The default criteria as a file: [criteria.example.json](criteria.example.json).

## Command line

```bash
# Detect, then write movie.clean.mp4 (no review step)
mbc2-cli movie.mp4

# Several videos, with Gemini
mbc2-cli --provider gemini ep01.mkv ep02.mkv ep03.mkv

# Only detect and write the report
mbc2-cli movie.mp4 --detect-only

# Cut using the report from an earlier run (edit report.json first if you like)
mbc2-cli movie.mp4 --cut-only

# Save the flagged shots as clips instead of removing them
mbc2-cli movie.mp4 --extract

# Use your own criteria file
mbc2-cli movie.mp4 --criteria my-rules.json

# Force CPU encoding (libx264), cap FFmpeg threads, or skip Gemini pre-screening
mbc2-cli movie.mp4 --cpu-only --threads 4
mbc2-cli --provider gemini --no-prescreen movie.mp4
```

`mbc2-cli --help` lists every option. `mbc2 --start a.mp4 b.mp4` opens the
window with those videos already running.

## How it works

1. ffmpeg reads the video once. It samples 2 frames per second at 768 px wide
   and records where the shot changes are.
2. Each second is sent to the model as one request: both frames plus every
   rule. The model returns a probability per rule.
3. Seconds with a borderline score (0.1 to 0.6) are checked again at 1280 px,
   one frame at a time, and the highest score is kept.
4. Flagged seconds that are close together are joined into segments. Each
   segment is extended to the shot change just before and just after it; where
   there is no shot change nearby it gets half a second of padding instead.
5. ffmpeg re-encodes the video without those segments. Re-encoding is what
   makes the cuts frame-accurate; stream copy can only cut on keyframes. mbc2
   auto-detects a hardware GPU encoder (`h264_nvenc`, `h264_qsv`, `h264_amf`, or
   `h264_videotoolbox`) and falls back to `libx264` on CPU (`--cpu-only` forces
   CPU). FFmpeg runs at `BelowNormal` / `nice` priority using half your logical
   cores by default (`--threads <N>` overrides this).

## Cost and speed

Measured on one 24-minute 1080p episode:
- **Detection:** about 3.4 million input tokens (**US $0.07**) with Jev through
  OpenRouter, or ~**US $0.02** with Gemini Decision 2 Hybrid video pre-screening
  (~85% cheaper than scanning every second).
- **Cutting / re-encoding:** ~30–60 seconds with a hardware GPU encoder (e.g.
  `h264_nvenc`), or several minutes on CPU with `libx264`.

## Limits

- **It samples 2 frames per second.** Something on screen for less than half a
  second can be missed.
- **Scores near the threshold are not perfectly repeatable.** The same frame
  can score a little differently between runs, so a borderline shot may be
  flagged in one run and not the next. The default threshold of 0.3 is
  deliberately low: a false hit removes a second or two, a miss leaves the
  shot in. This is the reason the review step is on by default.
- **The nudity rule was tuned on a single anime episode.** The French kiss
  rule has not been tested against a video that contains one. Review the
  results before trusting either on new material.
- **Constant frame rate is assumed** when cutting. Convert variable-frame-rate
  video first (`ffmpeg -i in.mp4 -fps_mode cfr out.mp4`).
- **Only the first audio track is kept, and subtitle tracks are dropped**,
  because their timing would no longer match. Burned-in subtitles are fine.
- **The window is in English.** The UI toolkit does not shape Arabic text
  correctly yet.

## Privacy

- Sampled frames are sent to the provider you choose. Read its data policy
  before using this on private footage. Gemini's free tier uses submitted
  content to improve Google's products.
- API keys are saved as plain text in your user config folder
  (`%APPDATA%\mbc2\settings.json` on Windows, `~/.config/mbc2/` on Linux,
  `~/Library/Application Support/mbc2/` on macOS).

## Tests

```bash
cargo test
```

## License

MIT. See [LICENSE](LICENSE).
