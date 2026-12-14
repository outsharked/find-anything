use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use find_extract_types::{IndexLine, LINE_METADATA};
use find_extract_types::ExtractorConfig;

mod photo_meta;
use tracing::warn;

#[derive(serde::Deserialize, Default)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    format: FfprobeFormat,
}

#[derive(serde::Deserialize, Default)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    r_frame_rate: Option<String>,
    #[serde(default)]
    channels: Option<u32>,
}

#[derive(serde::Deserialize, Default)]
struct FfprobeFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

/// Run `ffprobe` on `path` and return a complete set of `[VIDEO:...]` tags.
fn ffprobe_video_tags(ffprobe: &str, path: &Path) -> Vec<String> {
    let out = match std::process::Command::new(ffprobe)
        .args([
            "-v", "quiet",
            "-print_format", "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(path)
        .output()
    {
        Ok(o) if o.status.success() => o.stdout,
        Ok(o) => {
            warn!("ffprobe exited {:?} for {}", o.status.code(), path.display());
            return vec![];
        }
        Err(e) => {
            warn!("ffprobe failed for {}: {e}", path.display());
            return vec![];
        }
    };

    let probe: FfprobeOutput = match serde_json::from_slice(&out) {
        Ok(p) => p,
        Err(e) => {
            warn!("ffprobe JSON parse error for {}: {e}", path.display());
            return vec![];
        }
    };

    let mut parts = vec![];

    // Container format — use the first name from the comma-separated list
    if let Some(fmt) = &probe.format.format_name {
        let first = fmt.split(',').next().unwrap_or(fmt.as_str());
        parts.push(video_part("format", first));
    }

    // First video stream
    if let Some(vs) = probe.streams.iter().find(|s| s.codec_type.as_deref() == Some("video")) {
        if let Some(codec) = &vs.codec_name {
            parts.push(video_part("codec", codec));
        }
        if let (Some(w), Some(h)) = (vs.width, vs.height) {
            parts.push(video_part("resolution", &format!("{}x{}", w, h)));
        }
        if let Some(fps_str) = &vs.r_frame_rate {
            // r_frame_rate is a fraction like "30000/1001" or "25/1"
            if let Some((num, den)) = fps_str.split_once('/') {
                if let (Ok(n), Ok(d)) = (num.parse::<f64>(), den.parse::<f64>()) {
                    if d > 0.0 {
                        let fps = n / d;
                        let fps_display = if (fps - fps.round()).abs() < 0.01 {
                            format!("{}", fps.round() as u32)
                        } else {
                            format!("{:.2}", fps)
                        };
                        parts.push(video_part("fps", &fps_display));
                    }
                }
            }
        }
    }

    // First audio stream
    if let Some(audio) = probe.streams.iter().find(|s| s.codec_type.as_deref() == Some("audio")) {
        if let Some(codec) = &audio.codec_name {
            parts.push(video_part("audio_codec", codec));
        }
        if let Some(ch) = audio.channels {
            let label = match ch {
                1 => "mono".to_owned(),
                2 => "stereo".to_owned(),
                n => format!("{n}ch"),
            };
            parts.push(video_part("audio_channels", &label));
        }
    }

    // Duration from format block
    if let Some(dur_str) = &probe.format.duration {
        if let Ok(secs_f) = dur_str.parse::<f64>() {
            let total_secs = secs_f as u64;
            let mins = total_secs / 60;
            let secs = total_secs % 60;
            parts.push(video_part("duration", &format!("{}:{:02}", mins, secs)));
        }
    }

    parts
}

/// Extract metadata from media files (images, audio, video).
///
/// Supports:
/// - Images: EXIF metadata (JPEG, TIFF, HEIC, RAW formats)
/// - Audio: ID3/Vorbis/M4A tags (MP3, FLAC, M4A, AAC)
/// - Video: Format, resolution, duration (MP4, MKV, WebM, etc.)
///
/// # Arguments
/// * `path` - Path to the media file
/// * `_max_size_kb` - Maximum file size in KB (currently unused)
///
/// # Returns
/// Vector of IndexLine objects with metadata at line_number=0
pub fn extract(path: &Path, cfg: &ExtractorConfig) -> anyhow::Result<Vec<IndexLine>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    // Dispatch to appropriate extractor based on extension
    if is_image_ext(&ext) {
        extract_image(path)
    } else if is_audio_ext(&ext) {
        extract_audio(path, &path.to_string_lossy())
    } else if is_video_ext(&ext) {
        extract_video(path, &path.to_string_lossy(), cfg.ffprobe_path.as_deref())
    } else {
        Ok(vec![])
    }
}

/// Extract metadata from media bytes.
///
/// Writes bytes to a temp file with the correct extension and delegates to `extract`.
/// Used by `find-extract-dispatch` for archive members.
pub fn extract_from_bytes(bytes: &[u8], entry_name: &str, cfg: &ExtractorConfig) -> anyhow::Result<Vec<IndexLine>> {
    use std::io::Write;
    let ext = Path::new(entry_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let mut tmp = tempfile::Builder::new()
        .suffix(&format!(".{}", ext))
        .tempfile()?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    // Pass entry_name (not the temp path) so probe-failure warnings include the
    // original member name rather than an opaque temp-file path.
    if is_audio_ext(ext) {
        return extract_audio(tmp.path(), entry_name);
    }
    if is_video_ext(ext) {
        return extract_video(tmp.path(), entry_name, cfg.ffprobe_path.as_deref());
    }
    extract(tmp.path(), cfg)
}

/// Check if a file is a media file based on extension.
pub fn accepts(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext = ext.to_lowercase();
        is_image_ext(&ext) || is_audio_ext(&ext) || is_video_ext(&ext)
    } else {
        false
    }
}

// ============================================================================
// IMAGE EXTRACTION
// ============================================================================

fn extract_image(path: &Path) -> anyhow::Result<Vec<IndexLine>> {
    let file = File::open(path)?;
    let mut bufreader = BufReader::new(file);

    // Keywords, captions, titles and places (XMP / IPTC): what people actually search photos
    // for. They lead the metadata line, ahead of camera data.
    let described = photo_meta::read(path).parts();

    let mut parts: Vec<String> = match exif::Reader::new().read_from_container(&mut bufreader) {
        Ok(exif) => exif.fields()
            .filter_map(|field| {
                let tag = field.tag.to_string();
                let value = field.display_value().to_string();
                if !value.is_empty() && !value.starts_with('[') {
                    Some(format!("[EXIF:{}] {}", tag, value))
                } else {
                    None
                }
            })
            .collect(),
        Err(_) => vec![],
    };

    if !parts.is_empty() {
        parts.splice(0..0, described);
        return Ok(vec![IndexLine {
            archive_path: None,
            line_number: LINE_METADATA,
            content: parts.join(" "),
        }]);
    }

    // Fallback: read native image header for basic dimensions/color info.
    if let Some(mut parts) = extract_image_basic_parts(path) {
        parts.splice(0..0, described);
        return Ok(vec![IndexLine {
            archive_path: None,
            line_number: LINE_METADATA,
            content: parts.join(" "),
        }]);
    }

    let content = if described.is_empty() {
        "[IMAGE] no metadata available".to_string()
    } else {
        described.join(" ")
    };
    Ok(vec![IndexLine {
        archive_path: None,
        line_number: LINE_METADATA,
        content,
    }])
}

fn extract_image_basic_parts(path: &Path) -> Option<Vec<String>> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 34];
    let n = f.read(&mut buf).ok()?;
    if n < 2 {
        return None;
    }

    // JPEG: FF D8 — scan for SOF marker to get dimensions
    if buf[0] == 0xFF && buf[1] == 0xD8 {
        return extract_jpeg_basic_parts(&mut f);
    }

    if n < 8 {
        return None;
    }

    // PNG: \x89PNG\r\n\x1a\n
    if buf.starts_with(b"\x89PNG\r\n\x1a\n") && n >= 26 {
        let width  = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let height = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let bit_depth  = buf[24];
        let color_type = buf[25];
        let color_name = match color_type {
            0 => "Grayscale",
            2 => "RGB",
            3 => "Indexed",
            4 => "Grayscale+Alpha",
            6 => "RGBA",
            _ => "Unknown",
        };
        return Some(vec![
            image_part("dimensions", &format!("{}x{}", width, height)),
            image_part("bit_depth",  &bit_depth.to_string()),
            image_part("color",      color_name),
        ]);
    }

    // GIF: GIF87a or GIF89a
    if (buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a")) && n >= 10 {
        let width  = u16::from_le_bytes([buf[6], buf[7]]);
        let height = u16::from_le_bytes([buf[8], buf[9]]);
        return Some(vec![
            image_part("dimensions", &format!("{}x{}", width, height)),
        ]);
    }

    // WebP: RIFF....WEBP
    if buf.starts_with(b"RIFF") && n >= 12 && &buf[8..12] == b"WEBP" {
        if n >= 16 {
            let sub_chunk = &buf[12..16];
            if sub_chunk == b"VP8 " && n >= 30 {
                let frame_tag = (buf[20] as u32) | ((buf[21] as u32) << 8) | ((buf[22] as u32) << 16);
                if frame_tag & 1 == 0 && buf[23] == 0x9D && buf[24] == 0x01 && buf[25] == 0x2A {
                    let width  = u16::from_le_bytes([buf[26], buf[27]]) & 0x3FFF;
                    let height = u16::from_le_bytes([buf[28], buf[29]]) & 0x3FFF;
                    return Some(vec![
                        image_part("dimensions", &format!("{}x{}", width, height)),
                    ]);
                }
            } else if sub_chunk == b"VP8L" && n >= 25 && buf[20] == 0x2F {
                let packed = (buf[21] as u32) | ((buf[22] as u32) << 8) | ((buf[23] as u32) << 16) | ((buf[24] as u32) << 24);
                let width  = (packed & 0x3FFF) + 1;
                let height = ((packed >> 14) & 0x3FFF) + 1;
                return Some(vec![
                    image_part("dimensions", &format!("{}x{}", width, height)),
                ]);
            } else if sub_chunk == b"VP8X" && n >= 30 {
                let width  = (buf[24] as u32) | ((buf[25] as u32) << 8) | ((buf[26] as u32) << 16);
                let height = (buf[27] as u32) | ((buf[28] as u32) << 8) | ((buf[29] as u32) << 16);
                return Some(vec![
                    image_part("dimensions", &format!("{}x{}", width + 1, height + 1)),
                ]);
            }
        }
        return Some(vec![image_part("format", "WebP")]);
    }

    // BMP: BM
    if buf.starts_with(b"BM") && n >= 30 {
        let width     = i32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]).unsigned_abs();
        let height    = i32::from_le_bytes([buf[22], buf[23], buf[24], buf[25]]).unsigned_abs();
        let bit_count = u16::from_le_bytes([buf[28], buf[29]]);
        return Some(vec![
            image_part("dimensions", &format!("{}x{}", width, height)),
            image_part("bit_depth",  &bit_count.to_string()),
        ]);
    }

    None
}

fn image_part(key: &str, value: &str) -> String {
    format!("[IMAGE:{}] {}", key, value)
}

/// Scan a JPEG file for the SOF (Start of Frame) marker and extract dimensions.
/// Reads up to 64 KB, which is more than enough to find any JPEG SOF header.
fn extract_jpeg_basic_parts(f: &mut File) -> Option<Vec<String>> {
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut data = vec![0u8; 65536];
    let n = f.read(&mut data).ok()?;
    data.truncate(n);

    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut i = 2;
    while i + 3 < data.len() {
        if data[i] != 0xFF {
            break;
        }
        let marker = data[i + 1];

        // SOF markers: C0–C3, C5–C7, C9–CB, CD–CF (excluding C4=DHT, C8=JPG, CC=DAC)
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            // SOF layout: FF Cx | length(2) | precision(1) | height(2) | width(2) | components(1)
            if i + 9 < data.len() {
                let precision  = data[i + 4];
                let height     = u16::from_be_bytes([data[i + 5], data[i + 6]]);
                let width      = u16::from_be_bytes([data[i + 7], data[i + 8]]);
                let components = data[i + 9];
                let color = match components {
                    1 => "Grayscale",
                    3 => "YCbCr",
                    4 => "CMYK",
                    _ => "Unknown",
                };
                return Some(vec![
                    image_part("dimensions", &format!("{}x{}", width, height)),
                    image_part("bit_depth",  &precision.to_string()),
                    image_part("color",      color),
                ]);
            }
        }

        // Standalone markers have no length field
        if matches!(marker, 0xD8 | 0xD9 | 0x01) || marker < 0x02 {
            i += 2;
        } else {
            if i + 3 >= data.len() { break; }
            let length = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if length < 2 { break; }
            i += 2 + length;
        }
    }

    None
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "tiff" | "tif" | "heic" | "heif" | "webp"
        | "png" | "gif" | "bmp" | "cr2" | "cr3" | "nef" | "arw" | "orf" | "rw2"
    )
}

// ============================================================================
// AUDIO EXTRACTION
// ============================================================================

fn extract_audio(path: &Path, label: &str) -> anyhow::Result<Vec<IndexLine>> {
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;

    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Ok(vec![]),
    };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut format = match symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
    {
        Ok(f) => f,
        Err(e) => {
            warn!("audio probe failed for '{}': {e}", label);
            return Ok(vec![]);
        }
    };

    let mut parts: Vec<String> = Vec::new();

    // ── Tags ──────────────────────────────────────────────────────────────────
    // symphonia 0.6 exposes both pre-container metadata (ID3v1/ID3v2 around an
    // MP3) and container-native metadata (Vorbis comments, MP4 atoms) as
    // separate revisions in the format reader's metadata log, oldest first.
    // Read them all; when a tag key appears in several revisions the newest one
    // wins (e.g. ID3v2 over the 30-char-truncated ID3v1 copy).
    let mut revisions: Vec<Vec<(&'static str, String)>> = Vec::new();
    {
        let mut meta = format.metadata();
        loop {
            if let Some(rev) = meta.current() {
                revisions.push(collect_audio_tags(&rev.media.tags));
            }
            if meta.is_latest() {
                break;
            }
            meta.pop();
        }
    }
    let mut seen_keys: Vec<&'static str> = Vec::new();
    for rev_tags in revisions.iter().rev() {
        let mut rev_keys: Vec<&'static str> = Vec::new();
        for (key, value) in rev_tags {
            if seen_keys.contains(key) {
                continue;
            }
            parts.push(tag_part(key, value));
            if !rev_keys.contains(key) {
                rev_keys.push(key);
            }
        }
        seen_keys.extend(rev_keys);
    }

    // ── Technical metadata from the first audio track ─────────────────────────
    if let Some(track) = format.default_track(TrackType::Audio) {
        if let Some(params) = track.codec_params.as_ref().and_then(|p| p.audio()) {
            let codec = audio_codec_name(params.codec);
            if !codec.is_empty() {
                parts.push(audio_part("codec", codec));
            }

            if let Some(sr) = params.sample_rate {
                parts.push(audio_part("sample_rate", &format!("{sr} Hz")));
            }

            if let Some(ch) = &params.channels {
                let label = match ch.count() {
                    1 => "1 (mono)".to_string(),
                    2 => "2 (stereo)".to_string(),
                    n => n.to_string(),
                };
                parts.push(audio_part("channels", &label));
            }

            if let Some(bps) = params.bits_per_sample {
                parts.push(audio_part("bit_depth", &format!("{bps} bit")));
            }
        }

        if let (Some(n_frames), Some(tb)) = (track.num_frames, track.time_base) {
            let secs = (n_frames * tb.numer.get() as u64) / tb.denom.get() as u64;
            if secs > 0 {
                parts.push(audio_part("duration", &format!("{}:{:02}", secs / 60, secs % 60)));
            }
        }
    }

    if parts.is_empty() {
        return Ok(vec![]);
    }

    Ok(vec![IndexLine {
        archive_path: None,
        line_number: LINE_METADATA,
        content: parts.join(" "),
    }])
}

fn collect_audio_tags(tags: &[symphonia::core::meta::Tag]) -> Vec<(&'static str, String)> {
    use symphonia::core::meta::{RawValue, StandardTag};
    let mut out = Vec::new();
    for tag in tags {
        let key = match tag.std.as_ref() {
            Some(StandardTag::TrackTitle(_))  => "title",
            Some(StandardTag::Artist(_))      => "artist",
            Some(StandardTag::AlbumArtist(_)) => "album_artist",
            Some(StandardTag::Album(_))       => "album",
            // 0.6 splits the old `Date` into recording/release variants; MP4 `©day`
            // is a ReleaseDate, ID3 `TDRC` a RecordingDate.
            Some(StandardTag::RecordingDate(_))
            | Some(StandardTag::RecordingYear(_))
            | Some(StandardTag::ReleaseDate(_))
            | Some(StandardTag::ReleaseYear(_))
            | Some(StandardTag::OriginalRecordingDate(_)) => "year",
            Some(StandardTag::Genre(_))       => "genre",
            Some(StandardTag::Comment(_))     => "comment",
            Some(StandardTag::Composer(_))    => "composer",
            // MP4 `©wrt` (composer) is classified as Writer in 0.6; restrict to that
            // raw key so ID3 lyricist/writer frames aren't mislabelled.
            Some(StandardTag::Writer(_)) if tag.raw.key == "©wrt" => "composer",
            Some(StandardTag::TrackNumber(_)) => "track",
            Some(StandardTag::DiscNumber(_))  => "disc",
            _ => continue,
        };
        // Use the raw tag value (as written in the file, e.g. track "01").
        let value = match &tag.raw.value {
            RawValue::String(s)       => s.trim().to_string(),
            RawValue::StringList(l)   => l.iter().map(|s| s.trim()).collect::<Vec<_>>().join("/"),
            RawValue::UnsignedInt(n)  => n.to_string(),
            RawValue::SignedInt(n)    => n.to_string(),
            RawValue::Float(f)        => format!("{f}"),
            RawValue::Boolean(b)      => b.to_string(),
            _                         => continue, // skip binary (album art) and flags
        };
        // Several date variants can coexist (e.g. TDRC + TDRL); index one year.
        if key == "year" && out.iter().any(|(k, _)| *k == "year") {
            continue;
        }
        if !value.is_empty() {
            out.push((key, value));
        }
    }
    out
}

fn audio_codec_name(codec: symphonia::core::codecs::audio::AudioCodecId) -> &'static str {
    use symphonia::core::codecs::audio::well_known::*;
    match codec {
        CODEC_ID_MP3       => "MP3",
        CODEC_ID_FLAC      => "FLAC",
        CODEC_ID_VORBIS    => "Vorbis",
        CODEC_ID_AAC       => "AAC",
        CODEC_ID_ALAC      => "ALAC",
        CODEC_ID_PCM_S8    => "PCM",
        CODEC_ID_PCM_U8    => "PCM",
        CODEC_ID_PCM_S16LE => "PCM",
        CODEC_ID_PCM_S16BE => "PCM",
        CODEC_ID_PCM_S24LE => "PCM",
        CODEC_ID_PCM_S24BE => "PCM",
        CODEC_ID_PCM_S32LE => "PCM",
        CODEC_ID_PCM_S32BE => "PCM",
        CODEC_ID_PCM_F32LE => "PCM",
        CODEC_ID_PCM_F32BE => "PCM",
        CODEC_ID_PCM_F64LE => "PCM",
        CODEC_ID_PCM_F64BE => "PCM",
        _                  => "",
    }
}

fn tag_part(key: &str, value: &str) -> String {
    format!("[TAG:{}] {}", key, value)
}

fn audio_part(key: &str, value: &str) -> String {
    format!("[AUDIO:{}] {}", key, value)
}

pub fn is_audio_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp3" | "flac" | "ogg" | "m4a" | "aac" | "opus" | "wav"
    )
}

// ============================================================================
// VIDEO EXTRACTION
// ============================================================================

// ── nom-exif MediaParser (reused across calls via thread-local) ───────────────

thread_local! {
    static MEDIA_PARSER: std::cell::RefCell<nom_exif::MediaParser> =
        std::cell::RefCell::new(nom_exif::MediaParser::new());
}

fn extract_video(path: &Path, label: &str, ffprobe: Option<&str>) -> anyhow::Result<Vec<IndexLine>> {
    // If ffprobe is configured, use it exclusively — it provides a complete and
    // accurate picture (codec, fps, duration, audio) with no deduplication needed.
    if let Some(ffprobe_bin) = ffprobe {
        tracing::debug!("running ffprobe for {}", path.display());
        let parts = ffprobe_video_tags(ffprobe_bin, path);
        if !parts.is_empty() {
            return Ok(vec![IndexLine {
                archive_path: None,
                line_number: LINE_METADATA,
                content: parts.join(" "),
            }]);
        }
        // ffprobe returned nothing — fall through to nom-exif.
        warn!("ffprobe returned no data for {}, falling back to nom-exif", path.display());
    }

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        // nom-exif handles ISOBMFF and Matroska natively, with seek-based I/O.
        "mp4" | "m4v" | "mov" | "3gp" | "mkv" | "webm" | "mka" => {
            extract_video_nom_exif(path, &ext, label)
        }
        // Other formats: detect container from magic bytes, emit format line only.
        _ => extract_video_header_only(path),
    }
}

/// Parse video metadata using nom-exif (seek-based, no full-file read).
fn extract_video_nom_exif(path: &Path, ext: &str, label: &str) -> anyhow::Result<Vec<IndexLine>> {
    use nom_exif::{MediaSource, TrackInfo, TrackInfoTag};

    // has_track() was removed in nom-exif 3; parse_track() itself now returns
    // Err(TrackNotFound) for track-less sources, which the existing Err arm
    // below already handles the same way (fall back to make_meta_line).
    let ms = match MediaSource::open(path) {
        Ok(ms) => ms,
        Err(_) => return Ok(vec![make_meta_line(ext)]),
    };

    let parse_result = MEDIA_PARSER.with(|p| p.borrow_mut().parse_track(ms));
    let info: TrackInfo = match parse_result {
        Ok(info) => info,
        Err(e) => {
            warn!("nom_exif parse failed for '{}': {e}", label);
            return Ok(vec![make_meta_line(ext)]);
        }
    };

    let mut parts = vec![video_part("format", ext)];

    if let (Some(w), Some(h)) = (
        info.get(TrackInfoTag::Width).and_then(|v| v.as_u32()),
        info.get(TrackInfoTag::Height).and_then(|v| v.as_u32()),
    ) {
        parts.push(video_part("resolution", &format!("{}x{}", w, h)));
    }

    if let Some(ms) = info.get(TrackInfoTag::DurationMs).and_then(|v| v.as_u64()) {
        let total_secs = ms / 1000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        parts.push(video_part("duration", &format!("{}:{:02}", mins, secs)));
    }

    Ok(vec![IndexLine {
        archive_path: None,
        line_number: LINE_METADATA,
        content: parts.join(" "),
    }])
}

fn video_part(key: &str, value: &str) -> String {
    format!("[VIDEO:{}] {}", key, value)
}

fn make_meta_line(ext: &str) -> IndexLine {
    IndexLine {
        archive_path: None,
        line_number: LINE_METADATA,
        content: video_part("format", ext),
    }
}

/// For formats nom-exif doesn't support (AVI, WMV, FLV, etc.): detect the
/// container from magic bytes and emit a format line so the file is at least
/// findable by container type.
fn extract_video_header_only(path: &Path) -> anyhow::Result<Vec<IndexLine>> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Ok(vec![]),
    };
    let mut buf = [0u8; 16];
    let n = f.read(&mut buf).unwrap_or(0);
    if n < 4 {
        return Ok(vec![]);
    }

    // AVI: RIFF....AVI
    if &buf[..4] == b"RIFF" && n >= 12 && &buf[8..12] == b"AVI " {
        return Ok(vec![make_meta_line("avi")]);
    }
    // ASF / WMV / WMA: ASF Header Object GUID
    if n >= 16 && buf == [0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11,
                          0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C] {
        return Ok(vec![make_meta_line("wmv")]);
    }
    // FLV
    if n >= 3 && &buf[..3] == b"FLV" {
        return Ok(vec![make_meta_line("flv")]);
    }
    // MPEG-PS pack header or video sequence header
    if &buf[..4] == b"\x00\x00\x01\xBA" || &buf[..4] == b"\x00\x00\x01\xB3" {
        return Ok(vec![make_meta_line("mpeg")]);
    }
    // OGG (covers OGV)
    if &buf[..4] == b"OggS" {
        return Ok(vec![make_meta_line("ogv")]);
    }

    Ok(vec![])
}

pub fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "m4v" | "mkv" | "webm" | "ogv" | "ogg" | "avi" | "mov" | "wmv" | "flv" | "mpg" | "mpeg" | "3gp"
    )
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // ── Embedded fixtures ─────────────────────────────────────────────────────

    /// Small MP3 with full ID3v2 tags (title, artist, album, year, genre,
    /// comment, composer, album_artist, track number).
    static MP3_ID3V2: &[u8] = include_bytes!("../testdata/id3v2.mp3");

    /// Small FLAC (100 samples of silence) with Vorbis comment tags:
    /// title, artist, album, year.  Generated with `flac` 1.4.3.
    static FLAC_TAGGED: &[u8] = include_bytes!("../testdata/tagged.flac");

    /// 2s mono 44.1 kHz sine, Vorbis in OGG, tags: title, artist, album, date.
    /// `ffmpeg -f lavfi -i sine=frequency=440:duration=2 -ac 1 -ar 44100 -c:a libvorbis
    /// -metadata title="Test OGG" -metadata artist="OGG Artist" -metadata album="Ogg Album"
    /// -metadata date=2023 tagged.ogg`
    static OGG_TAGGED: &[u8] = include_bytes!("../testdata/tagged.ogg");

    /// 2s mono 44.1 kHz sine, AAC in M4A, tags: title, artist, album, date, composer.
    /// `ffmpeg -f lavfi -i sine=frequency=440:duration=2 -ac 1 -ar 44100 -c:a aac
    /// -metadata title="Test M4A" ... tagged.m4a`
    static M4A_TAGGED: &[u8] = include_bytes!("../testdata/tagged.m4a");

    /// Tiny real MP4 (64x48, ~1.88s, h264/yuv420p, 25fps), exercising the
    /// nom-exif ISOBMFF parsing path (extract_video_nom_exif). Generated with:
    /// `ffmpeg -f lavfi -i color=c=blue:s=64x48:d=2 -c:v libx264 -pix_fmt yuv420p
    /// -movflags +faststart tiny.mp4`
    static TINY_MP4: &[u8] = include_bytes!("../testdata/tiny.mp4");

    /// Small JPEG (32x24) with real EXIF tags (Make, Model, Orientation,
    /// DateTime), exercising the kamadak-exif path in extract_image directly
    /// (the synthetic make_jpeg_sof0() fixture used elsewhere has no EXIF
    /// segment, so it only ever hits the hand-rolled fallback header parser).
    /// Generated with Pillow: `img.save(path, exif=exif)`.
    static EXIF_JPEG: &[u8] = include_bytes!("../testdata/exif_sample.jpg");

    /// 16x12 JPEG tagged by exiftool 13.50 the way photo managers do: XMP dc:subject,
    /// dc:description and photoshop:City, the same in IPTC (UTF-8), plus EXIF Make:
    /// `exiftool -charset iptc=UTF8 -IPTC:Keywords=tram '-IPTC:Keywords=Fish & Chips'
    /// -XMP-dc:Subject=… -XMP-dc:Description=… -IPTC:Caption-Abstract=…
    /// -XMP-photoshop:City=Lisbon -IPTC:City=Lisbon -EXIF:Make=TestCam`
    static XMP_IPTC_JPEG: &[u8] = include_bytes!("../testdata/xmp_iptc_sample.jpg");

    /// 16x12 PNG with XMP (dc:subject tram, street; dc:description) in an iTXt chunk,
    /// written by exiftool 13.50.
    static XMP_PNG: &[u8] = include_bytes!("../testdata/xmp_sample.png");

    // ── Test helpers ──────────────────────────────────────────────────────────

    fn write_fixture(bytes: &[u8], suffix: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    fn has_containing(lines: &[IndexLine], s: &str) -> bool {
        lines.iter().any(|l| l.content.contains(s))
    }

    /// Build a minimal PCM WAV in memory (100 samples of silence).
    fn minimal_wav(sample_rate: u32, channels: u16, bps: u16) -> Vec<u8> {
        let n_samples: u32 = 100;
        let data_size  = n_samples * (bps as u32 / 8) * channels as u32;
        let block_align = channels * (bps / 8);
        let byte_rate   = sample_rate * block_align as u32;
        let chunk_size  = 36 + data_size;

        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&chunk_size.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());           // PCM format
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&sample_rate.to_le_bytes());
        v.extend_from_slice(&byte_rate.to_le_bytes());
        v.extend_from_slice(&block_align.to_le_bytes());
        v.extend_from_slice(&bps.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_size.to_le_bytes());
        v.extend(std::iter::repeat(0u8).take(data_size as usize));
        v
    }

    // ── Audio extraction tests ────────────────────────────────────────────────

    #[test]
    fn wav_mono_16bit_44khz() {
        let f = write_fixture(&minimal_wav(44100, 1, 16), ".wav");
        let lines = extract_audio(f.path(), "").unwrap();
        assert_eq!(lines.len(), 1, "audio produces one metadata line");
        assert!(has_containing(&lines, "[AUDIO:codec] PCM"),        "lines: {lines:?}");
        assert!(has_containing(&lines, "[AUDIO:sample_rate] 44100 Hz"));
        assert!(has_containing(&lines, "[AUDIO:channels] 1 (mono)"));
        assert!(has_containing(&lines, "[AUDIO:bit_depth] 16 bit"));
    }

    #[test]
    fn wav_stereo_24bit_48khz() {
        let f = write_fixture(&minimal_wav(48000, 2, 24), ".wav");
        let lines = extract_audio(f.path(), "").unwrap();
        assert!(has_containing(&lines, "[AUDIO:sample_rate] 48000 Hz"), "lines: {lines:?}");
        assert!(has_containing(&lines, "[AUDIO:channels] 2 (stereo)"));
        assert!(has_containing(&lines, "[AUDIO:bit_depth] 24 bit"));
    }

    #[test]
    fn mp3_extracts_id3v2_tags_and_stream_info() {
        let f = write_fixture(MP3_ID3V2, ".mp3");
        let lines = extract_audio(f.path(), "").unwrap();
        assert_eq!(lines.len(), 1, "audio produces one metadata line");
        let content = &lines[0].content;
        // Tags
        assert!(content.contains("[TAG:title]"),       "content: {content}");
        assert!(content.contains("[TAG:artist]"));
        assert!(content.contains("[TAG:album]"));
        assert!(content.contains("[TAG:year] 2015"));
        assert!(content.contains("[TAG:track]"));
        assert!(content.contains("[TAG:comment]"));
        assert!(content.contains("[TAG:composer]"));
        assert!(content.contains("[TAG:album_artist]"));
        // Stream info
        assert!(content.contains("[AUDIO:codec] MP3"));
        assert!(content.contains("[AUDIO:sample_rate] 44100 Hz"));
        assert!(content.contains("[AUDIO:channels] 1 (mono)"));
        // Full values from ID3v2, not the 30-char-truncated ID3v1 copy of the
        // same fields that the fixture also carries.
        assert!(content.contains("[TAG:title] This is a wonderful title isn't it? [TAG:"), "content: {content}");
        assert!(content.contains("[TAG:track] 01"), "raw track string preserved: {content}");
        assert!(!content.contains("isn' [TAG"), "ID3v1 truncation leaked: {content}");
        assert_eq!(content.matches("[TAG:title]").count(), 1, "one title, not one per revision: {content}");
    }

    #[test]
    fn ogg_vorbis_extracts_tags_and_stream_info() {
        let f = write_fixture(OGG_TAGGED, ".ogg");
        let lines = extract_audio(f.path(), "").unwrap();
        assert_eq!(lines.len(), 1, "audio produces one metadata line");
        let content = &lines[0].content;
        assert!(content.contains("[TAG:title] Test OGG"),    "content: {content}");
        assert!(content.contains("[TAG:artist] OGG Artist"));
        assert!(content.contains("[TAG:album] Ogg Album"));
        assert!(content.contains("[TAG:year] 2023"));
        assert!(content.contains("[AUDIO:codec] Vorbis"));
        assert!(content.contains("[AUDIO:sample_rate] 44100 Hz"));
        assert!(content.contains("[AUDIO:channels] 1 (mono)"));
    }

    #[test]
    fn m4a_aac_extracts_tags_and_stream_info() {
        let f = write_fixture(M4A_TAGGED, ".m4a");
        let lines = extract_audio(f.path(), "").unwrap();
        assert_eq!(lines.len(), 1, "audio produces one metadata line");
        let content = &lines[0].content;
        assert!(content.contains("[TAG:title] Test M4A"),    "content: {content}");
        assert!(content.contains("[TAG:artist] M4A Artist"));
        assert!(content.contains("[TAG:album] M4A Album"));
        assert!(content.contains("[TAG:composer] M4A Composer"));
        assert!(content.contains("[TAG:year] 2022"));
        assert!(content.contains("[AUDIO:codec] AAC"));
        assert!(content.contains("[AUDIO:sample_rate] 44100 Hz"));
        assert!(content.contains("[AUDIO:channels] 1 (mono)"));
    }

    #[test]
    fn flac_extracts_vorbis_comment_tags_and_stream_info() {
        let f = write_fixture(FLAC_TAGGED, ".flac");
        let lines = extract_audio(f.path(), "").unwrap();
        assert_eq!(lines.len(), 1, "audio produces one metadata line");
        let content = &lines[0].content;
        // Vorbis comment tags
        assert!(content.contains("[TAG:title] Test FLAC"),    "content: {content}");
        assert!(content.contains("[TAG:artist] FLAC Artist"));
        assert!(content.contains("[TAG:album] Test Album"));
        assert!(content.contains("[TAG:year] 2024"));
        // Stream info
        assert!(content.contains("[AUDIO:codec] FLAC"));
        assert!(content.contains("[AUDIO:sample_rate] 44100 Hz"));
        assert!(content.contains("[AUDIO:channels] 1 (mono)"));
        assert!(content.contains("[AUDIO:bit_depth] 16 bit"));
    }

    #[test]
    fn corrupt_audio_returns_empty_gracefully() {
        let f = write_fixture(b"this is not valid audio data at all", ".mp3");
        let lines = extract_audio(f.path(), "").unwrap();
        assert!(lines.is_empty(), "corrupt file should yield no lines, got: {lines:?}");
    }

    #[test]
    fn extract_dispatches_wav_by_extension() {
        let cfg = find_extract_types::ExtractorConfig::default();
        let f = write_fixture(&minimal_wav(44100, 1, 16), ".wav");
        let lines = extract(f.path(), &cfg).unwrap();
        assert!(!lines.is_empty(), "extract() should dispatch .wav to audio extractor");
    }

    #[test]
    fn extract_skips_unknown_extension() {
        let cfg = find_extract_types::ExtractorConfig::default();
        let f = write_fixture(b"irrelevant", ".xyz");
        let lines = extract(f.path(), &cfg).unwrap();
        assert!(lines.is_empty());
    }

    // ── Extension detection ───────────────────────────────────────────────────

    #[test]
    fn audio_ext_detection() {
        for ext in ["mp3", "flac", "ogg", "m4a", "aac", "opus", "wav"] {
            assert!(is_audio_ext(ext), "{ext} should be an audio ext");
        }
        assert!(!is_audio_ext("jpg"));
        assert!(!is_audio_ext("txt"));
        assert!(!is_audio_ext("mp4"));
    }

    // ── Extension detection: image and video ─────────────────────────────────

    #[test]
    fn image_ext_detection() {
        for ext in ["jpg", "jpeg", "png", "gif", "bmp", "webp", "tiff", "tif",
                    "heic", "heif", "cr2", "cr3", "nef", "arw", "orf", "rw2"] {
            assert!(is_image_ext(ext), "{ext} should be an image ext");
        }
        assert!(!is_image_ext("mp3"));
        assert!(!is_image_ext("mp4"));
        assert!(!is_image_ext("pdf"));
        assert!(!is_image_ext("txt"));
    }

    #[test]
    fn video_ext_detection() {
        for ext in ["mp4", "m4v", "mkv", "webm", "ogv", "avi", "mov", "wmv",
                    "flv", "mpg", "mpeg", "3gp"] {
            assert!(is_video_ext(ext), "{ext} should be a video ext");
        }
        assert!(!is_video_ext("mp3"));
        assert!(!is_video_ext("jpg"));
        assert!(!is_video_ext("txt"));
    }

    // ── accepts() ─────────────────────────────────────────────────────────────

    #[test]
    fn accepts_image_audio_video_paths() {
        assert!(accepts(Path::new("photo.jpg")));
        assert!(accepts(Path::new("photo.PNG"))); // uppercase
        assert!(accepts(Path::new("song.mp3")));
        assert!(accepts(Path::new("song.FLAC")));
        assert!(accepts(Path::new("video.mp4")));
        assert!(accepts(Path::new("clip.AVI")));
    }

    #[test]
    fn rejects_non_media_paths() {
        assert!(!accepts(Path::new("doc.pdf")));
        assert!(!accepts(Path::new("text.txt")));
        assert!(!accepts(Path::new("noextension")));
        assert!(!accepts(Path::new("")));
    }

    // ── extract_from_bytes() ─────────────────────────────────────────────────

    #[test]
    fn extract_from_bytes_dispatches_wav() {
        let cfg = find_extract_types::ExtractorConfig::default();
        let bytes = minimal_wav(44100, 2, 16);
        let lines = extract_from_bytes(&bytes, "recording.wav", &cfg).unwrap();
        assert!(!lines.is_empty(), "extract_from_bytes should extract WAV metadata");
        assert!(has_containing(&lines, "[AUDIO:codec] PCM"), "lines: {lines:?}");
    }

    #[test]
    fn extract_from_bytes_garbage_audio_returns_empty() {
        let cfg = find_extract_types::ExtractorConfig::default();
        let lines = extract_from_bytes(b"not audio", "garbage.mp3", &cfg).unwrap();
        assert!(lines.is_empty());
    }

    // ── Image header parsing ─────────────────────────────────────────────────

    fn make_png_header(width: u32, height: u32, bit_depth: u8, color_type: u8) -> Vec<u8> {
        let mut v = vec![0u8; 26];
        v[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        v[16..20].copy_from_slice(&width.to_be_bytes());
        v[20..24].copy_from_slice(&height.to_be_bytes());
        v[24] = bit_depth;
        v[25] = color_type;
        v
    }

    fn make_gif_header(width: u16, height: u16) -> Vec<u8> {
        let mut v = vec![0u8; 10];
        v[0..6].copy_from_slice(b"GIF89a");
        v[6..8].copy_from_slice(&width.to_le_bytes());
        v[8..10].copy_from_slice(&height.to_le_bytes());
        v
    }

    fn make_bmp_header(width: u32, height: u32, bpp: u16) -> Vec<u8> {
        let mut v = vec![0u8; 30];
        v[0..2].copy_from_slice(b"BM");
        v[18..22].copy_from_slice(&(width as i32).to_le_bytes());
        v[22..26].copy_from_slice(&(height as i32).to_le_bytes());
        v[28..30].copy_from_slice(&bpp.to_le_bytes());
        v
    }

    /// Minimal JPEG: SOI (FF D8) immediately followed by SOF0 (FF C0).
    fn make_jpeg_sof0(width: u16, height: u16, precision: u8, components: u8) -> Vec<u8> {
        let mut v = vec![0u8; 12];
        v[0] = 0xFF; v[1] = 0xD8; // SOI
        v[2] = 0xFF; v[3] = 0xC0; // SOF0
        v[4] = 0x00; v[5] = 0x09; // segment length (9)
        v[6] = precision;
        v[7..9].copy_from_slice(&height.to_be_bytes());
        v[9..11].copy_from_slice(&width.to_be_bytes());
        v[11] = components;
        v
    }

    #[test]
    fn png_rgb_dimensions_extracted() {
        let bytes = make_png_header(800, 600, 8, 2); // color_type=2 → RGB
        let f = write_fixture(&bytes, ".png");
        let lines = extract_image(f.path()).unwrap();
        let content = lines.iter().map(|l| &l.content).find(|c| c.contains("dimensions"))
            .expect("should have dimensions");
        assert!(content.contains("800x600"), "content: {content}");
        assert!(content.contains("[IMAGE:bit_depth] 8"), "content: {content}");
        assert!(content.contains("[IMAGE:color] RGB"), "content: {content}");
    }

    #[test]
    fn png_rgba_color_type() {
        let bytes = make_png_header(10, 10, 8, 6); // color_type=6 → RGBA
        let f = write_fixture(&bytes, ".png");
        let lines = extract_image(f.path()).unwrap();
        assert!(lines.iter().any(|l| l.content.contains("RGBA")), "lines: {lines:?}");
    }

    #[test]
    fn gif_dimensions_extracted() {
        let bytes = make_gif_header(320, 240);
        let f = write_fixture(&bytes, ".gif");
        let lines = extract_image(f.path()).unwrap();
        assert!(!lines.is_empty());
        let content = &lines[0].content;
        assert!(content.contains("320x240"), "content: {content}");
    }

    #[test]
    fn bmp_dimensions_and_bpp_extracted() {
        let bytes = make_bmp_header(1920, 1080, 24);
        let f = write_fixture(&bytes, ".bmp");
        let lines = extract_image(f.path()).unwrap();
        assert!(!lines.is_empty());
        let content = &lines[0].content;
        assert!(content.contains("1920x1080"), "content: {content}");
        assert!(content.contains("[IMAGE:bit_depth] 24"), "content: {content}");
    }

    #[test]
    fn jpeg_ycbcr_dimensions_extracted() {
        let bytes = make_jpeg_sof0(200, 100, 8, 3); // 3 components → YCbCr
        let f = write_fixture(&bytes, ".jpg");
        let lines = extract_image(f.path()).unwrap();
        assert!(!lines.is_empty());
        let content = &lines[0].content;
        assert!(content.contains("200x100"), "content: {content}");
        assert!(content.contains("[IMAGE:color] YCbCr"), "content: {content}");
    }

    #[test]
    fn jpeg_grayscale_color_type() {
        let bytes = make_jpeg_sof0(64, 64, 8, 1); // 1 component → Grayscale
        let f = write_fixture(&bytes, ".jpg");
        let lines = extract_image(f.path()).unwrap();
        assert!(lines.iter().any(|l| l.content.contains("Grayscale")), "lines: {lines:?}");
    }

    #[test]
    fn jpeg_extracts_real_exif_tags() {
        let f = write_fixture(EXIF_JPEG, ".jpg");
        let lines = extract_image(f.path()).unwrap();
        assert_eq!(lines.len(), 1, "image produces one metadata line, got: {lines:?}");
        let content = &lines[0].content;
        assert!(content.contains("Acme Corp"), "content: {content}");
        assert!(content.contains("Widget Camera X"), "content: {content}");
    }

    #[test]
    fn jpeg_keywords_and_caption_lead_the_metadata_line() {
        let f = write_fixture(XMP_IPTC_JPEG, ".jpg");
        let lines = extract_image(f.path()).unwrap();
        assert_eq!(lines.len(), 1, "image produces one metadata line, got: {lines:?}");
        let content = &lines[0].content;
        assert!(
            content.starts_with("[IMAGE:keywords] tram, Fish & Chips [IMAGE:description] A yellow tram climbs a hill in Alfama. [IMAGE:location] Lisbon"),
            "XMP and IPTC merged, ahead of EXIF: {content}"
        );
        assert!(content.contains("[EXIF:Make] \"TestCam\""), "EXIF still there: {content}");
    }

    #[test]
    fn png_keywords_and_caption_are_extracted() {
        let f = write_fixture(XMP_PNG, ".png");
        let lines = extract_image(f.path()).unwrap();
        let content = &lines[0].content;
        assert!(content.starts_with("[IMAGE:keywords] tram, street [IMAGE:description] A tram in a PNG."), "{content}");
        assert!(content.contains("[IMAGE:dimensions] 16x12"), "header fallback still there: {content}");
    }

    #[test]
    fn corrupt_image_returns_fallback_line() {
        let f = write_fixture(b"not an image at all", ".jpg");
        let lines = extract_image(f.path()).unwrap();
        // Should return the "no metadata available" fallback, not panic
        assert!(!lines.is_empty(), "corrupt image should return a fallback line");
    }

    #[test]
    fn extract_dispatches_png_to_image_extractor() {
        let cfg = find_extract_types::ExtractorConfig::default();
        let bytes = make_png_header(100, 100, 8, 2);
        let f = write_fixture(&bytes, ".png");
        let lines = extract(f.path(), &cfg).unwrap();
        assert!(!lines.is_empty());
        assert!(has_containing(&lines, "[IMAGE:"), "should have image metadata");
    }

    // ── Video header-only detection ───────────────────────────────────────────

    fn check_video_format(magic: &[u8], ext: &str, expected_format: &str) {
        let cfg = find_extract_types::ExtractorConfig::default();
        let f = write_fixture(magic, ext);
        let lines = extract(f.path(), &cfg).unwrap();
        assert!(!lines.is_empty(), "should produce at least one line for {ext}");
        assert!(
            has_containing(&lines, expected_format),
            "{ext}: expected '{expected_format}' in lines: {lines:?}"
        );
    }

    #[test]
    fn avi_header_detected() {
        let mut magic = vec![0u8; 12];
        magic[0..4].copy_from_slice(b"RIFF");
        magic[8..12].copy_from_slice(b"AVI ");
        check_video_format(&magic, ".avi", "avi");
    }

    #[test]
    fn flv_header_detected() {
        check_video_format(b"FLV\x01\x00\x00\x00\x00", ".flv", "flv");
    }

    #[test]
    fn mpeg_pack_header_detected() {
        check_video_format(b"\x00\x00\x01\xBA\x00\x00\x00\x00", ".mpg", "mpeg");
    }

    #[test]
    fn ogg_header_detected() {
        check_video_format(b"OggS\x00\x00\x00\x00\x00\x00\x00\x00", ".ogv", "ogv");
    }

    #[test]
    fn wmv_guid_detected() {
        let magic: [u8; 16] = [0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11,
                                0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C];
        check_video_format(&magic, ".wmv", "wmv");
    }

    #[test]
    fn mp4_extracts_resolution_and_duration_via_nom_exif() {
        // Exercises extract_video_nom_exif directly (no ffprobe configured),
        // since that's the only test in this file that actually invokes
        // nom-exif's ISOBMFF parser rather than the magic-byte fallback.
        let cfg = find_extract_types::ExtractorConfig::default();
        let f = write_fixture(TINY_MP4, ".mp4");
        let lines = extract(f.path(), &cfg).unwrap();
        assert_eq!(lines.len(), 1, "video produces one metadata line, got: {lines:?}");
        let content = &lines[0].content;
        assert!(content.contains("[VIDEO:format] mp4"), "content: {content}");
        assert!(content.contains("[VIDEO:resolution] 64x48"), "content: {content}");
        assert!(content.contains("[VIDEO:duration]"), "content: {content}");
    }

    #[test]
    fn unknown_video_bytes_returns_empty() {
        let cfg = find_extract_types::ExtractorConfig::default();
        let f = write_fixture(b"unknowncontent", ".avi");
        let lines = extract(f.path(), &cfg).unwrap();
        // Unknown magic bytes in a video file → empty (no format detected)
        assert!(lines.is_empty(), "unknown magic should yield no lines, got: {lines:?}");
    }
}
