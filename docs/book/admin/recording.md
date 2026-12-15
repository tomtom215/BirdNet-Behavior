# Recording & Retention

How audio is captured, segmented, and eventually purged.

## Capture & segmentation

Incoming audio is split into fixed-length segments before inference. Two settings shape this:

| Setting | Env var / flag | Default | What it does |
|---|---|---|---|
| Segment duration | `BIRDNET_SEGMENT_DURATION` / `--segment-duration` | `15` | Length (seconds) of each recorded segment: a whole number from 3 to 600. |
| Overlap | `BIRDNET_OVERLAP` / `--overlap` | `0.0` | Seconds of overlap between consecutive analysis chunks. A small overlap (e.g. `1.5`) helps catch calls that straddle a chunk boundary, at some CPU cost. |

## Recording schedule

By default the station listens **all day**. To record only during chosen windows, set a schedule:

```dotenv
BIRDNET_RECORDING_SCHEDULE=all-day      # default
```

The same choice is on **Settings → Capture → Location & Recording Schedule**. Set the
variable only to pin it: an environment variable wins over the settings page,
which then shows your choice while the station runs this one.

The schedule is `all-day`, `solar` (sunrise to sunset, from your location) or
`fixed:HH:MM-HH:MM` (UTC). The Settings page and `PUT /api/v2/settings` refuse
anything else, and a fixed window that does not end after it starts: the
scheduler cannot express one that crosses midnight, so it would be ignored and
the station would record all day. A `RECORDING_SCHEDULE` like that in `birdnet.conf`
is a `--doctor` warning, not a refusal. The clip format (`wav`, `mp3`, `flac`, `ogg`)
and the species-info site (`ebird`, `allaboutbirds`, `none`) are held to the
same lists `--doctor` uses for the config file.

**Why there is no Opus or AAC clip format** (birdnet-go has both). Measured on 2026-10-21 with the project's own decoder on a 3 s clip encoded four ways: WAV and Ogg Vorbis decode; Opus fails with "unsupported audio codec" and AAC in an `.m4a` with "no suitable format reader found". The spectrogram decodes the stored clip with that decoder, and the recording-file parser accepts only `wav`, `flac` and `mp3` names, so an Opus or AAC clip would have no spectrogram until the decoder gained an `ffmpeg` fallback (symphonia has no Opus decoder at all). The encoders are there (ffmpeg 6.1.1 on Ubuntu lists `libopus` and `aac`; the Docker image installs that ffmpeg; Fedora's `ffmpeg-free` was not checked), but a lossy clip format that the rest of the station cannot read is worse than the three it has. Ogg Vorbis already gives a small lossy clip.

The [scheduler](../reference/architecture.md) computes sunrise and sunset from your latitude/longitude, so schedules can be anchored to solar events (e.g. the dawn-chorus window) rather than fixed clock times. This is also what powers the day/night cues in the dashboard and the kiosk night mode.

> Set your **location** accurately — sunrise/sunset, the species-frequency filter, and any solar-anchored schedule all depend on it.

## Privacy threshold

`BIRDNET_PRIVACY_THRESHOLD` (default `0.04` on BirdNET+ V3.0.1; `0.0`, disabled, on BirdNET V2.4 which uses `PRIVACY_RANK=10`) discards every analysis window in which the model's confidence for a **human** class (speech, whistling, other human sounds) reaches the value, and the windows either side of it, so casual conversation near the mic isn't written to disk. The confidence is read from the model's output before the detection threshold applies, so the setting binds on its own: changing the detection threshold does not change what the privacy filter does. Lower values suppress more. `0.04` is the empirically calibrated default for V3.0.1; *lower* it if the microphone is near a patio or path, and raise it if birdsong is being suppressed (or set `0.0` explicitly to disable it).

A saved clip is longer than the window it was detected in (see `EXTRACTION_LENGTH` and `PRE_CAPTURE_SECS`), so the filter also drops any detection whose clip would reach a window where it heard a voice, however many windows away that is. And while the filter is on, a clip is cut from its own recording segment only, never extended into the segment before or after: the filter judges each segment on its own, so it cannot vouch for a neighbour's audio. A detection within a second or two of a segment's start or end therefore gets a shorter clip.

## Retention — how clips are purged

Retention is **disk-based by default**, with an optional age limit on top:

- **Keep Clip Audio (days)** (`BIRDNET_CLIP_RETENTION_DAYS`, `--clip-retention-days`, default `0` = keep for ever) reclaims the audio of detections older than N days.
- Once the disk crosses `DISK_PURGE_THRESHOLD` (default **95%**, in `birdnet.conf`), the disk manager deletes a tenth of the clips at each pass, taken from the species with the most clips first, the lowest-confidence clip of that species first and then the oldest, and never taking a species below `PURGE_SPECIES_FLOOR` clips (default 5). With `FULL_DISK=keep` it stops recording instead and deletes nothing.
- At most `BIRDNET_MAX_FILES_PER_SPECIES` (`--max-files-per-species`, default `0` = unlimited) clips are kept per species.
- **Locked** clips are *never* purged — lock anything you want to keep permanently from the [Today](../guide/today.md) page or a species' recordings. (Except on a station whose `--watch-dir` is its recordings directory, which neither installer sets up: see [Backups & Recovery](./backups.md#storage--retention).)
- The clip of a detection someone has confirmed, rejected or commented on is kept by all three limits as a locked one is, unless `BIRDNET_RETAIN_REVIEWED_AUDIO=false` (`--retain-reviewed-audio false`).
- A disk over the threshold whose purge finds only clips it keeps is reported, not purged: the `purge-nothing-deletable` health condition and the `birdnet_purge_nothing_deletable` metric say so until there is something it may delete. Unlock clips, lower `PURGE_SPECIES_FLOOR`, set `BIRDNET_RETAIN_REVIEWED_AUDIO=false`, or move other data off the disk.

The detection rows in the database are kept regardless; purging only removes the audio files, not the history. Once a day the station also reconciles the database with the recordings folder: a detection whose clip is no longer on disk, whatever removed it, is marked as pruned so its play button goes away, and any half-written `.part` file older than an hour is removed. The count reaches the log and the `birdnet_orphaned_clips` metric. The [storage breakdown](./backups.md) on the Backups page shows how much space recordings are using.
