# Criteria & Report Reference

## `criteria.json` Schema

Generate a starting file with `mbc2-cli --print-default-criteria > criteria.json`.

```json
{
  "context": "Consecutive frames from an animated show:",
  "rules": [
    {
      "name": "nudity",
      "enabled": true,
      "threshold": 0.3,
      "statement": "The frames depict nudity: exposed female breasts or nipples, exposed genitals, bare buttocks, or a fully unclothed person. Swimsuits, underwear and shirtless men do not count."
    },
    {
      "name": "french_kiss",
      "enabled": true,
      "threshold": 0.3,
      "statement": "The frames show two characters kissing mouth-to-mouth in a passionate, open-mouthed or prolonged (French) kiss. A kiss on the cheek, forehead or hand, a hug, or faces merely close together do not count."
    }
  ],
  "sampling": {
    "frames_per_second": 2,
    "width": 768,
    "recheck_width": 1280,
    "recheck_band": [0.1, 0.6]
  },
  "cutting": {
    "padding": 0.5,
    "merge_gap": 1.5,
    "snap_to_shots": true,
    "snap_window": 1.5,
    "scene_threshold": 0.3
  }
}
```

### Validation Rules (enforced by `mbc2-cli`)

- At least one rule must have `"enabled": true` with a non-empty `"statement"`.
- Every `rule.name` must be unique, 1–64 chars, ASCII letters/digits/`_`/`-` only (no spaces).
- `sampling.frames_per_second` must be at least `1`.

### Writing High-Precision Rules

1. **Set `context` to match the footage:**
   - Anime / cartoons: `"Consecutive frames from an animated show:"`
   - Movies / TV: `"Consecutive frames from a live-action movie:"`
   - Gameplay / streams: `"Consecutive frames from a video game stream:"`
2. **State explicit exclusions inside `statement`:** Decision models return calibrated probabilities for the exact proposition. Exclusions cut false positives dramatically.
   - Example (`graphic_violence`):
     `"The frames show graphic violence, heavy blood splatter, severe open wounds, or gore. Mild action fighting, weapons without blood, or red clothing do not count."`
   - Example (`smoking`):
     `"The frames show a person actively smoking a cigarette, cigar, vape, or pipe with visible smoke or held in the mouth. Background steam, fog, or fire do not count."`
3. **Threshold tuning (`0.0`–`1.0`):**
   - `0.3` (default): recall-biased for Jev; catches borderline shots, best paired with review.
   - `0.5`–`0.7`: stricter precision when running unattended auto-cut.
   - Changing ONLY `threshold` or `cutting` reuses cached per-second scores in `<stem>.mbc2/` ($0 API cost).
   - Changing `context`, a rule's `name`/`statement`, `sampling.frames_per_second`, `sampling.width`, provider, or model changes the cache fingerprint and triggers re-scoring.

---

## `report.json` Structure & Editing

Located at `<video_stem>.mbc2/report.json` next to the input video:

```json
{
  "video": "/abs/path/to/episode.mp4",
  "duration": 1467.04,
  "provider": "openrouter",
  "model": "typesafe/jev-1.16",
  "seconds_checked": 1467,
  "seconds_flagged": 18,
  "seconds_refused_or_blocked": [],
  "seconds_failed": [],
  "input_tokens": 3400000,
  "cost_usd": 0.0712,
  "segments": [
    {
      "start": 102.5,
      "end": 110.2,
      "start_time": "00:01:42.500",
      "end_time": "00:01:50.200",
      "reasons": ["nudity"],
      "max_scores": { "nudity": 0.96 },
      "frames": [
        { "time": 103.0, "path": "/abs/path/to/episode.mbc2/frames/f_000207.jpg" }
      ]
    }
  ]
}
```

### Editing Before `--cut-only`

`mbc2-cli --cut-only` reads `segments[].start` and `segments[].end` (in seconds) from `report.json`:
- **Skip a false positive:** Delete that object from `segments`.
- **Tighten or widen a cut:** Edit `start` and `end` (floats in seconds, within `0.0..duration`).
- **Keep everything:** Leave `segments: []` (cutting becomes a no-op).
