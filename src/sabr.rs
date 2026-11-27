use crate::engine::{RetryPolicy, TransferError, classify_error_retryability};
use crate::file_io::{compute_hashes, finalize_part_file};
use crate::limiter::TokenBucketLimiter;
use crate::models::{
    DownloadStatus, DownloadTask, SabrDownloadSpec, SabrFormatSpec, SegmentState, SegmentStatus,
};
use crate::probe::to_header_map;
use crate::stream::{try_ffmpeg_av_mux, try_ffmpeg_av_mux_aac_fallback, try_ffmpeg_remux};
use anyhow::{Context, Result};
use base64::Engine as _;
use chrono::Utc;
use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, HeaderValue, ORIGIN, REFERER};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{Duration, Instant, sleep, timeout};
use url::Url;

const UMP_MEDIA_HEADER: u32 = 20;
const UMP_MEDIA: u32 = 21;
const UMP_MEDIA_END: u32 = 22;
const UMP_NEXT_REQUEST_POLICY: u32 = 35;
const UMP_FORMAT_INIT_METADATA: u32 = 42;
const UMP_SABR_REDIRECT: u32 = 43;
const UMP_SABR_ERROR: u32 = 44;
const UMP_SABR_CONTEXT_UPDATE: u32 = 57;
const UMP_STREAM_PROTECTION_STATUS: u32 = 58;
const UMP_SABR_CONTEXT_SENDING_POLICY: u32 = 59;
const UMP_END_OF_TRACK: u32 = 62;

// ─── Minimal Zero-Dependency Protobuf Codec ──────────────────────────────────

fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            out.push(b | 0x80);
        } else {
            out.push(b);
            break;
        }
    }
}

fn pb_field_varint(field_num: u32, val: u64, out: &mut Vec<u8>) {
    pb_varint(((field_num as u64) << 3) | 0, out);
    pb_varint(val, out);
}

fn pb_field_bytes(field_num: u32, data: &[u8], out: &mut Vec<u8>) {
    pb_varint(((field_num as u64) << 3) | 2, out);
    pb_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum PbVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

fn pb_read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() && shift < 64 {
        let b = data[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn pb_decode(data: &[u8]) -> Vec<(u32, PbVal<'_>)> {
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < data.len() {
        let Some(tag) = pb_read_varint(data, &mut pos) else {
            break;
        };
        let fnum = (tag >> 3) as u32;
        let wtype = (tag & 7) as u8;
        match wtype {
            0 => {
                let Some(v) = pb_read_varint(data, &mut pos) else {
                    break;
                };
                out.push((fnum, PbVal::Varint(v)));
            }
            1 => {
                if pos + 8 > data.len() {
                    break;
                }
                let v = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
                pos += 8;
                out.push((fnum, PbVal::Fixed64(v)));
            }
            2 => {
                let Some(len) = pb_read_varint(data, &mut pos) else {
                    break;
                };
                let len = len as usize;
                if pos + len > data.len() {
                    break;
                }
                out.push((fnum, PbVal::Bytes(&data[pos..pos + len])));
                pos += len;
            }
            5 => {
                if pos + 4 > data.len() {
                    break;
                }
                let v = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                pos += 4;
                out.push((fnum, PbVal::Fixed32(v)));
            }
            _ => break,
        }
    }
    out
}

fn decode_b64_flex(raw: &str) -> Option<Vec<u8>> {
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cleaned.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .or_else(|_| {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(cleaned.trim_end_matches('='))
        })
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&cleaned))
        .ok()
}

// ─── Streaming UMP (Universal Media Protocol) Frame Decoder ──────────────────

struct UmpDecoder {
    buf: Vec<u8>,
}

impl UmpDecoder {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    fn read_varint_at(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
        if pos >= buf.len() {
            return None;
        }
        let b0 = buf[pos];
        if b0 < 128 {
            return Some((b0 as u32, pos + 1));
        }
        if b0 < 192 {
            if pos + 2 > buf.len() {
                return None;
            }
            let val = ((b0 & 0x3F) as u32) | ((buf[pos + 1] as u32) << 6);
            return Some((val, pos + 2));
        }
        if b0 < 224 {
            if pos + 3 > buf.len() {
                return None;
            }
            let val = ((b0 & 0x1F) as u32)
                | ((buf[pos + 1] as u32) << 5)
                | ((buf[pos + 2] as u32) << 13);
            return Some((val, pos + 3));
        }
        if b0 < 240 {
            if pos + 4 > buf.len() {
                return None;
            }
            let val = ((b0 & 0x0F) as u32)
                | ((buf[pos + 1] as u32) << 4)
                | ((buf[pos + 2] as u32) << 12)
                | ((buf[pos + 3] as u32) << 20);
            return Some((val, pos + 4));
        }
        if pos + 5 > buf.len() {
            return None;
        }
        let val = u32::from_le_bytes(buf[pos + 1..pos + 5].try_into().unwrap());
        Some((val, pos + 5))
    }

    fn next_part(&mut self) -> Option<(u32, Vec<u8>)> {
        let (part_type, pos1) = Self::read_varint_at(&self.buf, 0)?;
        let (part_size, pos2) = Self::read_varint_at(&self.buf, pos1)?;
        let end = pos2.checked_add(part_size as usize)?;
        if end > self.buf.len() {
            return None;
        }
        let payload = self.buf[pos2..end].to_vec();
        self.buf.drain(..end);
        Some((part_type, payload))
    }
}

// ─── Track & Request State Machine ───────────────────────────────────────────

struct SabrTrack {
    format: SabrFormatSpec,
    file: File,
    init_written: bool,
    written_segments: HashSet<i32>,
    max_segment_num: i32,
    end_segment_num: Option<i64>,
    end_time_ms: Option<i64>,
    buffered_ms: i64,
    buffered_ticks: i64,
    timescale: i32,
    bytes_written: u64,
    completed: bool,
}

impl SabrTrack {
    fn is_done(&self) -> bool {
        if self.completed {
            return true;
        }
        if let Some(end_seg) = self.end_segment_num {
            if end_seg > 0 && (self.max_segment_num as i64) >= end_seg {
                return true;
            }
        }
        false
    }

    fn encode_format_id(&self) -> Vec<u8> {
        let mut out = Vec::new();
        pb_field_varint(1, self.format.itag as u64, &mut out);
        if self.format.last_modified > 0 {
            pb_field_varint(2, self.format.last_modified, &mut out);
        }
        if let Some(ref xt) = self.format.xtags {
            if !xt.is_empty() {
                pb_field_bytes(3, xt.as_bytes(), &mut out);
            }
        }
        out
    }

    fn encode_buffered_range(&self) -> Option<Vec<u8>> {
        if self.max_segment_num <= 0 {
            return None;
        }
        let fid = self.encode_format_id();
        let mut tr = Vec::new();
        pb_field_varint(1, 0, &mut tr);
        pb_field_varint(2, self.buffered_ticks.max(1) as u64, &mut tr);
        pb_field_varint(3, self.timescale.max(1) as u64, &mut tr);

        let mut out = Vec::new();
        pb_field_bytes(1, &fid, &mut out);
        pb_field_varint(2, 0, &mut out); // start_time_ms
        pb_field_varint(3, self.buffered_ms.max(1) as u64, &mut out); // duration_ms
        pb_field_varint(4, 1, &mut out); // start_segment_index
        pb_field_varint(5, self.max_segment_num as u64, &mut out); // end_segment_index
        pb_field_bytes(6, &tr, &mut out);
        Some(out)
    }
}

#[derive(Debug, Default)]
struct ActiveSegment {
    video_id: String,
    itag: i32,
    is_init: bool,
    segment_num: i32,
    start_ms: i64,
    duration_ms: i64,
    duration_ticks: i64,
    timescale: i32,
    data: Vec<u8>,
}

fn parse_media_header(raw: &[u8]) -> Option<ActiveSegment> {
    let mut seg = ActiveSegment::default();
    let mut has_itag = false;
    for (fnum, val) in pb_decode(raw) {
        match (fnum, val) {
            (2, PbVal::Bytes(b)) => seg.video_id = String::from_utf8_lossy(b).to_string(),
            (3, PbVal::Varint(v)) => {
                seg.itag = v as i32;
                has_itag = true;
            }
            (8, PbVal::Varint(v)) => seg.is_init = v != 0,
            (9, PbVal::Varint(v)) => seg.segment_num = v as i32,
            (11, PbVal::Varint(v)) => seg.start_ms = v as i64,
            (12, PbVal::Varint(v)) => seg.duration_ms = v as i64,
            (13, PbVal::Bytes(b)) => {
                for (kf, kv) in pb_decode(b) {
                    if kf == 1 {
                        if let PbVal::Varint(it) = kv {
                            seg.itag = it as i32;
                            has_itag = true;
                        }
                    }
                }
            }
            (15, PbVal::Bytes(b)) => {
                let mut st = 0i64;
                let mut dt = 0i64;
                let mut ts = 1000i32;
                for (kf, kv) in pb_decode(b) {
                    match (kf, kv) {
                        (1, PbVal::Varint(v)) => st = v as i64,
                        (2, PbVal::Varint(v)) => dt = v as i64,
                        (3, PbVal::Varint(v)) => ts = (v as i32).max(1),
                        _ => {}
                    }
                }
                seg.duration_ticks = dt;
                seg.timescale = ts;
                if seg.duration_ms == 0 && dt > 0 && ts > 0 {
                    seg.duration_ms = (dt.saturating_mul(1000)) / (ts as i64);
                }
                if seg.start_ms == 0 && st > 0 && ts > 0 {
                    seg.start_ms = (st.saturating_mul(1000)) / (ts as i64);
                }
            }
            _ => {}
        }
    }
    has_itag.then_some(seg)
}

fn extract_header_id_from_media_header(raw: &[u8]) -> Option<u32> {
    for (fnum, val) in pb_decode(raw) {
        if fnum == 1 {
            if let PbVal::Varint(v) = val {
                return Some(v as u32);
            }
        }
    }
    None
}

fn build_abr_request(
    player_time_ms: i64,
    elapsed_ms: u64,
    ustreamer_bytes: &[u8],
    client_info_bytes: &[u8],
    po_token_bytes: Option<&[u8]>,
    playback_cookie: Option<&[u8]>,
    sabr_contexts: &HashMap<i32, Vec<u8>>,
    active_ctx_types: &HashSet<i32>,
    video_track: Option<&SabrTrack>,
    audio_track: Option<&SabrTrack>,
) -> Vec<u8> {
    let mut abr_state = Vec::new();
    if let Some(vt) = video_track {
        if let Some(h) = vt.format.height.filter(|&h| h > 0) {
            pb_field_varint(21, h as u64, &mut abr_state); // sticky_resolution
        }
    }
    pb_field_varint(22, 0, &mut abr_state); // client_viewport_is_flexible
    pb_field_varint(23, 80_000_000, &mut abr_state); // bandwidth_estimate (80 MB/s)
    pb_field_varint(28, player_time_ms.max(0) as u64, &mut abr_state); // player_time_ms
    pb_field_varint(29, elapsed_ms, &mut abr_state); // time_since_last_seek
    pb_field_varint(34, 2, &mut abr_state); // visibility = fullscreen
    pb_field_varint(36, elapsed_ms, &mut abr_state); // elapsed_wall_time_ms
    pb_field_varint(39, elapsed_ms, &mut abr_state); // time_since_last_action_ms
    let track_bits = match (video_track, audio_track) {
        (Some(_), Some(_)) => 0u64, // VIDEO_AND_AUDIO
        (None, Some(_)) => 1u64,    // AUDIO_ONLY
        (Some(_), None) => 0u64,
        (None, None) => 0u64,
    };
    pb_field_varint(40, track_bits, &mut abr_state);
    pb_field_varint(71, 1, &mut abr_state); // enable_sabr_host_fallback
    pb_field_varint(85, 0, &mut abr_state); // supports_change_type

    let mut sctx = Vec::new();
    if !client_info_bytes.is_empty() {
        pb_field_bytes(1, client_info_bytes, &mut sctx);
    } else {
        let mut fallback_ci = Vec::new();
        pb_field_bytes(1, b"en", &mut fallback_ci);
        pb_field_varint(16, 1, &mut fallback_ci); // WEB
        pb_field_bytes(17, b"2.20261125.00.00", &mut fallback_ci);
        pb_field_bytes(1, &fallback_ci, &mut sctx);
    }
    if let Some(pot) = po_token_bytes {
        if !pot.is_empty() {
            pb_field_bytes(2, pot, &mut sctx);
        }
    }
    if let Some(ck) = playback_cookie {
        if !ck.is_empty() {
            pb_field_bytes(3, ck, &mut sctx);
        }
    }
    for (&ctype, cval) in sabr_contexts {
        if active_ctx_types.contains(&ctype) {
            let mut sc = Vec::new();
            pb_field_varint(1, ctype as u64, &mut sc);
            pb_field_bytes(2, cval, &mut sc);
            pb_field_bytes(5, &sc, &mut sctx);
        } else {
            pb_field_varint(6, ctype as u64, &mut sctx);
        }
    }

    let mut body = Vec::new();
    pb_field_bytes(1, &abr_state, &mut body);

    // Tag 2: initialization_format_ids for tracks still needing their init segment.
    if let Some(vt) = video_track {
        if !vt.init_written {
            pb_field_bytes(2, &vt.encode_format_id(), &mut body);
        }
    }
    if let Some(at) = audio_track {
        if !at.init_written {
            pb_field_bytes(2, &at.encode_format_id(), &mut body);
        }
    }

    // Tag 3: buffered_ranges for already-written segments.
    if let Some(vt) = video_track {
        if let Some(br) = vt.encode_buffered_range() {
            pb_field_bytes(3, &br, &mut body);
        }
    }
    if let Some(at) = audio_track {
        if let Some(br) = at.encode_buffered_range() {
            pb_field_bytes(3, &br, &mut body);
        }
    }

    // Tag 5: video_playback_ustreamer_config
    pb_field_bytes(5, ustreamer_bytes, &mut body);

    // Tag 16: selected_audio_format_ids
    if let Some(at) = audio_track {
        if !at.is_done() {
            pb_field_bytes(16, &at.encode_format_id(), &mut body);
        }
    }
    // Tag 17: selected_video_format_ids
    if let Some(vt) = video_track {
        if !vt.is_done() {
            pb_field_bytes(17, &vt.encode_format_id(), &mut body);
        }
    }
    // Tag 19: streamer_context
    pb_field_bytes(19, &sctx, &mut body);
    body
}

fn set_url_rn(raw_url: &str, rn: u32) -> String {
    let Ok(mut parsed) = Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != "rn")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("rn", &rn.to_string());
    }
    parsed.to_string()
}

/// Pure-Rust YouTube SABR / UMP (`application/vnd.yt-ump`) streaming downloader & lossless muxer.
/// Mirrors IDM's modern YouTube SABR handling using the browser's live authorized session context.
pub async fn run_sabr_download(
    client: Client,
    task: &mut DownloadTask,
    retry_policy: RetryPolicy,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    mut pause_rx: watch::Receiver<bool>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    let spec: SabrDownloadSpec = task
        .sabr
        .clone()
        .context("SABR download missing SABR specification")?;

    let ustreamer_bytes = decode_b64_flex(&spec.ustreamer_config_b64)
        .context("invalid SABR ustreamer config base64")?;
    let client_info_bytes = spec
        .client_info_b64
        .as_deref()
        .and_then(decode_b64_flex)
        .unwrap_or_default();
    let po_token_bytes = spec.po_token_b64.as_deref().and_then(decode_b64_flex);
    let mut playback_cookie = spec
        .playback_cookie_b64
        .as_deref()
        .and_then(decode_b64_flex);

    let mut sabr_contexts: HashMap<i32, Vec<u8>> = HashMap::new();
    let mut active_ctx_types: HashSet<i32> = HashSet::new();
    for (ct, b64) in &spec.sabr_contexts {
        if let Some(bytes) = decode_b64_flex(b64) {
            sabr_contexts.insert(*ct, bytes);
            active_ctx_types.insert(*ct);
        }
    }

    fs::create_dir_all(&task.save_dir)?;
    let video_part = task.part_path();
    let audio_part = task
        .save_dir
        .join(format!("{}.velox.sabr.audio.part", task.filename));

    let mut video_track = match spec.video_format.clone() {
        Some(vf) => Some(SabrTrack {
            format: vf,
            file: File::create(&video_part)?,
            init_written: false,
            written_segments: HashSet::new(),
            max_segment_num: 0,
            end_segment_num: None,
            end_time_ms: spec.duration_ms.map(|d| d as i64),
            buffered_ms: 0,
            buffered_ticks: 0,
            timescale: 1000,
            bytes_written: 0,
            completed: false,
        }),
        None => None,
    };

    let mut audio_track = match spec.audio_format.clone() {
        Some(af) => Some(SabrTrack {
            format: af,
            file: File::create(&audio_part)?,
            init_written: false,
            written_segments: HashSet::new(),
            max_segment_num: 0,
            end_segment_num: None,
            end_time_ms: spec.duration_ms.map(|d| d as i64),
            buffered_ms: 0,
            buffered_ticks: 0,
            timescale: 1000,
            bytes_written: 0,
            completed: false,
        }),
        None => None,
    };

    if video_track.is_none() && audio_track.is_none() {
        anyhow::bail!("SABR task has neither video nor audio format selected");
    }

    let est_video_bytes = video_track
        .as_ref()
        .and_then(|t| t.format.content_length)
        .unwrap_or(0);
    let est_audio_bytes = audio_track
        .as_ref()
        .and_then(|t| t.format.content_length)
        .unwrap_or(0);
    let est_total = est_video_bytes + est_audio_bytes;
    if est_total > 0 {
        task.total_bytes = Some(est_total);
    }

    // Build 1-2 clean track rows in the Progress Popup connection table (Video + Audio).
    let mut seg_rows = Vec::new();
    if video_track.is_some() {
        seg_rows.push(SegmentState {
            id: 0,
            start: 0,
            end: est_video_bytes.saturating_sub(1),
            downloaded: 0,
            status: SegmentStatus::Active,
            ewma_bps: 0.0,
            worker_id: Some(0),
            info: "SABR Video — Connecting...".into(),
        });
    }
    if audio_track.is_some() {
        let aid = seg_rows.len() as u32;
        seg_rows.push(SegmentState {
            id: aid,
            start: est_video_bytes,
            end: est_video_bytes.saturating_add(est_audio_bytes).saturating_sub(1),
            downloaded: 0,
            status: SegmentStatus::Active,
            ewma_bps: 0.0,
            worker_id: Some(aid),
            info: "SABR Audio — Connecting...".into(),
        });
    }
    task.segments = seg_rows;
    task.status = DownloadStatus::Downloading;
    task.error = None;
    task.updated_at = Utc::now();
    on_progress(task);

    let mut base_hdrs = to_header_map(&task.headers);
    base_hdrs.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-protobuf"),
    );
    base_hdrs.insert(ACCEPT, HeaderValue::from_static("application/vnd.yt-ump"));
    base_hdrs.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    if !base_hdrs.contains_key(ORIGIN) {
        base_hdrs.insert(ORIGIN, HeaderValue::from_static("https://www.youtube.com"));
    }
    if !base_hdrs.contains_key(REFERER) {
        base_hdrs.insert(REFERER, HeaderValue::from_static("https://www.youtube.com/"));
    }

    let mut current_url = spec.sabr_url.clone();
    let mut rn: u32 = 1;
    let started_at = Instant::now();
    let mut last_ui_tick = Instant::now();
    let mut last_ui_bytes = 0u64;
    let mut ewma_bps = 0.0f64;
    let mut consecutive_empty = 0u32;
    let mut consecutive_sps_reject = 0u32;
    let mut http_retries = 0u32;
    let max_http_retries = if retry_policy.enabled {
        retry_policy.max_conn_retries.max(3)
    } else {
        0
    };
    let stall_secs = retry_policy.stall_timeout_secs.max(20);

    loop {
        if *pause_rx.borrow() {
            task.status = DownloadStatus::Paused;
            task.speed_bps = 0.0;
            task.eta_seconds = None;
            for s in &mut task.segments {
                if s.status == SegmentStatus::Active {
                    s.status = SegmentStatus::Pending;
                    s.info = "Paused".into();
                }
            }
            on_progress(task);
            return Ok(());
        }

        let v_done = video_track.as_ref().map(|t| t.is_done()).unwrap_or(true);
        let a_done = audio_track.as_ref().map(|t| t.is_done()).unwrap_or(true);
        if v_done && a_done {
            break;
        }

        // Advance player_time_ms to the lagging unfinished track.
        let player_time_ms = match (&video_track, &audio_track) {
            (Some(vt), Some(at)) if !vt.is_done() && !at.is_done() => {
                vt.buffered_ms.min(at.buffered_ms)
            }
            (Some(vt), _) if !vt.is_done() => vt.buffered_ms,
            (_, Some(at)) if !at.is_done() => at.buffered_ms,
            _ => 0,
        };

        let req_body = build_abr_request(
            player_time_ms,
            started_at.elapsed().as_millis() as u64,
            &ustreamer_bytes,
            &client_info_bytes,
            po_token_bytes.as_deref(),
            playback_cookie.as_deref(),
            &sabr_contexts,
            &active_ctx_types,
            video_track.as_ref(),
            audio_track.as_ref(),
        );
        let req_url = set_url_rn(&current_url, rn);
        rn = rn.saturating_add(1);

        let resp_res = tokio::select! {
            _ = pause_rx.changed() => {
                task.status = DownloadStatus::Paused;
                task.speed_bps = 0.0;
                on_progress(task);
                return Ok(());
            }
            r = timeout(
                Duration::from_secs(stall_secs),
                client.post(&req_url).headers(base_hdrs.clone()).body(req_body).send(),
            ) => r,
        };

        let resp = match resp_res {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let err: anyhow::Error = e.into();
                let (retryable, _) = classify_error_retryability(&err);
                if retryable && http_retries < max_http_retries {
                    http_retries += 1;
                    sleep(Duration::from_millis(500 * http_retries as u64)).await;
                    continue;
                }
                return Err(err);
            }
            Err(_) => {
                if http_retries < max_http_retries {
                    http_retries += 1;
                    sleep(Duration::from_millis(600 * http_retries as u64)).await;
                    continue;
                }
                return Err(TransferError::Timeout { secs: stall_secs }.into());
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let status_u16 = status.as_u16();
            let err: anyhow::Error = TransferError::HttpStatus {
                status: status_u16,
                url: req_url,
                retry_after_secs: None,
            }
            .into();
            let (retryable, _) = classify_error_retryability(&err);
            let any_written = video_track.as_ref().is_some_and(|t| t.bytes_written > 0)
                || audio_track.as_ref().is_some_and(|t| t.bytes_written > 0);
            if retryable && !(matches!(status_u16, 401 | 403) && !any_written) && http_retries < max_http_retries {
                http_retries += 1;
                sleep(Duration::from_millis(700 * http_retries as u64)).await;
                continue;
            }
            return Err(err);
        }
        http_retries = 0;

        let mut decoder = UmpDecoder::new();
        let mut active_segs: HashMap<u32, ActiveSegment> = HashMap::new();
        let mut req_media_bytes = 0u64;
        let mut redirected = false;
        let mut backoff_ms = 0u64;
        let mut sps_status = 0u64;
        let mut sabr_err_msg: Option<String> = None;

        let mut body_stream = resp.bytes_stream();
        loop {
            let next_chunk = tokio::select! {
                _ = pause_rx.changed() => {
                    task.status = DownloadStatus::Paused;
                    task.speed_bps = 0.0;
                    on_progress(task);
                    return Ok(());
                }
                timed = timeout(Duration::from_secs(stall_secs), body_stream.next()) => {
                    match timed {
                        Ok(item) => item,
                        Err(_) => return Err(TransferError::Timeout { secs: stall_secs }.into()),
                    }
                }
            };
            let Some(chunk_res) = next_chunk else {
                break;
            };
            let chunk = chunk_res.context("SABR stream read error")?;
            if chunk.is_empty() {
                continue;
            }

            global_limiter.acquire(chunk.len()).await;
            task_limiter.acquire(chunk.len()).await;
            decoder.feed(&chunk);

            while let Some((ptype, payload)) = decoder.next_part() {
                match ptype {
                    UMP_FORMAT_INIT_METADATA => {
                        let mut fmt_itag = 0i32;
                        let mut end_seg = 0i64;
                        let mut end_ms = 0i64;
                        let mut end_ticks = 0i64;
                        let mut end_ts = 1000i64;
                        for (k, v) in pb_decode(&payload) {
                            match (k, v) {
                                (2, PbVal::Bytes(fb)) => {
                                    for (fk, fv) in pb_decode(fb) {
                                        if fk == 1 {
                                            if let PbVal::Varint(it) = fv {
                                                fmt_itag = it as i32;
                                            }
                                        }
                                    }
                                }
                                (3, PbVal::Varint(v)) => end_ms = v as i64,
                                (4, PbVal::Varint(v)) => end_seg = v as i64,
                                (9, PbVal::Varint(v)) => end_ticks = v as i64,
                                (10, PbVal::Varint(v)) => end_ts = (v as i64).max(1),
                                _ => {}
                            }
                        }
                        if end_ms == 0 && end_ticks > 0 {
                            end_ms = end_ticks.saturating_mul(1000) / end_ts;
                        }
                        for tr_opt in [&mut video_track, &mut audio_track] {
                            if let Some(tr) = tr_opt {
                                if tr.format.itag == fmt_itag {
                                    if end_seg > 0 {
                                        tr.end_segment_num = Some(end_seg);
                                    }
                                    if end_ms > 0 {
                                        tr.end_time_ms = Some(end_ms);
                                    }
                                }
                            }
                        }
                    }
                    UMP_MEDIA_HEADER => {
                        if let Some(hid) = extract_header_id_from_media_header(&payload) {
                            if let Some(seg) = parse_media_header(&payload) {
                                if seg.video_id.is_empty() || seg.video_id == spec.video_id {
                                    active_segs.insert(hid, seg);
                                }
                            }
                        }
                    }
                    UMP_MEDIA => {
                        if let Some((hid, hdr_bytes)) = UmpDecoder::read_varint_at(&payload, 0) {
                            if payload.len() > hdr_bytes {
                                if let Some(seg) = active_segs.get_mut(&hid) {
                                    seg.data.extend_from_slice(&payload[hdr_bytes..]);
                                }
                            }
                        }
                    }
                    UMP_MEDIA_END => {
                        if let Some((hid, _)) = UmpDecoder::read_varint_at(&payload, 0) {
                            if let Some(seg) = active_segs.remove(&hid) {
                                let target_track = if video_track
                                    .as_ref()
                                    .is_some_and(|t| t.format.itag == seg.itag)
                                {
                                    video_track.as_mut()
                                } else if audio_track
                                    .as_ref()
                                    .is_some_and(|t| t.format.itag == seg.itag)
                                {
                                    audio_track.as_mut()
                                } else {
                                    None
                                };

                                if let Some(tr) = target_track {
                                    if seg.is_init {
                                        if !tr.init_written && !seg.data.is_empty() {
                                            tr.file.write_all(&seg.data)?;
                                            tr.init_written = true;
                                            tr.bytes_written += seg.data.len() as u64;
                                            req_media_bytes += seg.data.len() as u64;
                                        }
                                    } else if seg.segment_num > 0
                                        && tr.written_segments.insert(seg.segment_num)
                                    {
                                        if !seg.data.is_empty() {
                                            tr.file.write_all(&seg.data)?;
                                            tr.bytes_written += seg.data.len() as u64;
                                            req_media_bytes += seg.data.len() as u64;
                                        }
                                        if seg.segment_num > tr.max_segment_num {
                                            tr.max_segment_num = seg.segment_num;
                                        }
                                        if seg.duration_ms > 0 {
                                            tr.buffered_ms = tr
                                                .buffered_ms
                                                .max(seg.start_ms + seg.duration_ms)
                                                .max(tr.buffered_ms + seg.duration_ms);
                                        } else {
                                            tr.buffered_ms += 5_000;
                                        }
                                        if seg.duration_ticks > 0 && seg.timescale > 0 {
                                            tr.timescale = seg.timescale;
                                            tr.buffered_ticks += seg.duration_ticks;
                                        } else {
                                            tr.buffered_ticks = tr.buffered_ms;
                                            tr.timescale = 1000;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    UMP_NEXT_REQUEST_POLICY => {
                        for (k, v) in pb_decode(&payload) {
                            match (k, v) {
                                (4, PbVal::Varint(ms)) => backoff_ms = ms.min(3_000),
                                (7, PbVal::Bytes(ck)) => playback_cookie = Some(ck.to_vec()),
                                _ => {}
                            }
                        }
                    }
                    UMP_SABR_REDIRECT => {
                        for (k, v) in pb_decode(&payload) {
                            if k == 1 {
                                if let PbVal::Bytes(u) = v {
                                    let next_u = String::from_utf8_lossy(u).to_string();
                                    if next_u.starts_with("http") {
                                        current_url = next_u;
                                        redirected = true;
                                    }
                                }
                            }
                        }
                    }
                    UMP_SABR_CONTEXT_UPDATE => {
                        let mut ctype = None;
                        let mut cval = None;
                        let mut send_def = false;
                        for (k, v) in pb_decode(&payload) {
                            match (k, v) {
                                (1, PbVal::Varint(t)) => ctype = Some(t as i32),
                                (3, PbVal::Bytes(b)) => cval = Some(b.to_vec()),
                                (4, PbVal::Varint(b)) => send_def = b != 0,
                                _ => {}
                            }
                        }
                        if let (Some(t), Some(val)) = (ctype, cval) {
                            sabr_contexts.insert(t, val);
                            if send_def {
                                active_ctx_types.insert(t);
                            }
                        }
                    }
                    UMP_SABR_CONTEXT_SENDING_POLICY => {
                        for (k, v) in pb_decode(&payload) {
                            if let PbVal::Varint(t) = v {
                                let ti = t as i32;
                                match k {
                                    1 => {
                                        active_ctx_types.insert(ti);
                                    }
                                    2 => {
                                        active_ctx_types.remove(&ti);
                                    }
                                    3 => {
                                        sabr_contexts.remove(&ti);
                                        active_ctx_types.remove(&ti);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    UMP_STREAM_PROTECTION_STATUS => {
                        for (k, v) in pb_decode(&payload) {
                            if k == 1 {
                                if let PbVal::Varint(st) = v {
                                    sps_status = st;
                                }
                            }
                        }
                    }
                    UMP_END_OF_TRACK => {
                        if let Some(vt) = video_track.as_mut() {
                            if vt.bytes_written > 0 {
                                vt.completed = true;
                            }
                        }
                        if let Some(at) = audio_track.as_mut() {
                            if at.bytes_written > 0 {
                                at.completed = true;
                            }
                        }
                    }
                    UMP_SABR_ERROR => {
                        let mut etype = String::new();
                        let mut ecode = 0u64;
                        for (k, v) in pb_decode(&payload) {
                            match (k, v) {
                                (1, PbVal::Bytes(b)) => etype = String::from_utf8_lossy(b).into_owned(),
                                (2, PbVal::Varint(c)) => ecode = c,
                                _ => {}
                            }
                        }
                        sabr_err_msg = Some(format!("SABR error {} (code {})", etype, ecode));
                    }
                    _ => {}
                }
            }

            // Live telemetry tick
            if last_ui_tick.elapsed() >= Duration::from_millis(160) {
                let v_bytes = video_track.as_ref().map(|t| t.bytes_written).unwrap_or(0);
                let a_bytes = audio_track.as_ref().map(|t| t.bytes_written).unwrap_or(0);
                let total_dl = v_bytes + a_bytes;
                let dt = last_ui_tick.elapsed().as_secs_f64().max(0.05);
                let inst = total_dl.saturating_sub(last_ui_bytes) as f64 / dt;
                ewma_bps = if ewma_bps == 0.0 {
                    inst
                } else {
                    ewma_bps * 0.65 + inst * 0.35
                };
                last_ui_bytes = total_dl;
                last_ui_tick = Instant::now();

                task.downloaded_bytes = total_dl;
                if let Some(tot) = task.total_bytes {
                    if total_dl > tot {
                        task.total_bytes = Some(total_dl);
                    }
                }
                task.speed_bps = ewma_bps;
                task.eta_seconds = task.total_bytes.and_then(|tot| {
                    let rem = tot.saturating_sub(total_dl);
                    (ewma_bps > 1.0).then(|| (rem as f64 / ewma_bps).ceil() as u64)
                });
                let mut row_i = 0usize;
                if let Some(ref vt) = video_track {
                    if let Some(seg) = task.segments.get_mut(row_i) {
                        seg.downloaded = vt.bytes_written;
                        seg.ewma_bps = ewma_bps;
                        seg.info = if vt.is_done() {
                            "Video complete".into()
                        } else if let Some(es) = vt.end_segment_num {
                            format!("Receiving video seg {}/{}...", vt.max_segment_num, es)
                        } else {
                            format!("Receiving video seg {}...", vt.max_segment_num)
                        };
                    }
                    row_i += 1;
                }
                if let Some(ref at) = audio_track {
                    if let Some(seg) = task.segments.get_mut(row_i) {
                        seg.downloaded = at.bytes_written;
                        seg.info = if at.is_done() {
                            "Audio complete".into()
                        } else if let Some(es) = at.end_segment_num {
                            format!("Receiving audio seg {}/{}...", at.max_segment_num, es)
                        } else {
                            format!("Receiving audio seg {}...", at.max_segment_num)
                        };
                    }
                }
                task.updated_at = Utc::now();
                on_progress(task);
            }
        }

        if let Some(err_txt) = sabr_err_msg {
            anyhow::bail!("{}", err_txt);
        }

        if req_media_bytes > 0 {
            consecutive_empty = 0;
            consecutive_sps_reject = 0;
        } else if redirected {
            continue;
        } else if sps_status == 3 {
            consecutive_sps_reject += 1;
            if consecutive_sps_reject >= 2 {
                anyhow::bail!(
                    "YouTube attestation required — play the video for 2 seconds in Chrome/Firefox so the browser session token is active, then click Download again"
                );
            }
        } else {
            consecutive_empty += 1;
            if consecutive_empty >= 3 {
                let any_data = video_track
                    .as_ref()
                    .map(|t| t.bytes_written > 0)
                    .unwrap_or(false)
                    || audio_track
                        .as_ref()
                        .map(|t| t.bytes_written > 0)
                        .unwrap_or(false);
                if any_data {
                    break;
                }
                anyhow::bail!("YouTube SABR stream returned no media segments");
            }
        }

        if backoff_ms > 0 {
            tokio::select! {
                _ = pause_rx.changed() => {
                    task.status = DownloadStatus::Paused;
                    task.speed_bps = 0.0;
                    on_progress(task);
                    return Ok(());
                }
                _ = sleep(Duration::from_millis(backoff_ms)) => {}
            }
        }
    }

    // Flush & close track files before muxing.
    let has_video = video_track.as_ref().is_some_and(|t| t.bytes_written > 0);
    let has_audio = audio_track.as_ref().is_some_and(|t| t.bytes_written > 0);
    if let Some(vt) = video_track {
        vt.file.sync_all()?;
        drop(vt);
    }
    if let Some(at) = audio_track {
        at.file.sync_all()?;
        drop(at);
    }

    for seg in &mut task.segments {
        seg.status = SegmentStatus::Completed;
        seg.worker_id = None;
        seg.info = "Completed".into();
    }

    task.status = DownloadStatus::Muxing;
    task.speed_bps = 0.0;
    on_progress(task);

    let target = task.target_path();
    let final_dest = if has_video && has_audio {
        let muxed = try_ffmpeg_av_mux(&video_part, &audio_part, &target)?
            || try_ffmpeg_av_mux_aac_fallback(&video_part, &audio_part, &target)?;
        let _ = fs::remove_file(&audio_part);
        if muxed {
            let _ = fs::remove_file(&video_part);
            target
        } else {
            finalize_part_file(&video_part, &target, task.overwrite_existing)?
        }
    } else if has_video {
        let _ = fs::remove_file(&audio_part);
        if try_ffmpeg_remux(&video_part, &target)? {
            let _ = fs::remove_file(&video_part);
            target
        } else {
            finalize_part_file(&video_part, &target, task.overwrite_existing)?
        }
    } else {
        let _ = fs::remove_file(&video_part);
        finalize_part_file(&audio_part, &target, task.overwrite_existing)?
    };

    if let Some(new_name) = final_dest.file_name().and_then(|s| s.to_str()) {
        task.filename = new_name.to_string();
    }
    let final_len = fs::metadata(&final_dest).map(|m| m.len()).unwrap_or(0);
    task.total_bytes = Some(final_len);
    task.downloaded_bytes = final_len;
    if let Ok(hashes) = compute_hashes(&final_dest) {
        task.actual_sha256 = Some(hashes.sha256.clone());
        task.actual_md5 = Some(hashes.md5);
        task.actual_crc32 = Some(hashes.crc32);
        task.checksum_verified = task
            .expected_sha256
            .as_ref()
            .map(|e| e.eq_ignore_ascii_case(&hashes.sha256));
    }
    task.status = DownloadStatus::Completed;
    task.speed_bps = 0.0;
    task.eta_seconds = Some(0);
    task.completed_at = Some(Utc::now());
    on_progress(task);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_ump_varint(v: u32, out: &mut Vec<u8>) {
        if v < 128 {
            out.push(v as u8);
        } else if v < 16384 {
            out.push(((v & 0x3F) as u8) | 0x80);
            out.push((v >> 6) as u8);
        } else {
            out.push(0xF0);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    #[test]
    fn decodes_chunked_ump_stream_and_media_headers() {
        let mut mh = Vec::new();
        pb_field_varint(1, 7, &mut mh); // header_id = 7
        pb_field_bytes(2, b"7kr9ILeFJzY", &mut mh); // video_id
        pb_field_varint(3, 299, &mut mh); // itag = 299
        pb_field_varint(9, 1, &mut mh); // seg_num = 1
        pb_field_varint(11, 0, &mut mh); // start_ms = 0
        pb_field_varint(12, 5000, &mut mh); // duration_ms = 5000

        let mut media_payload = vec![7u8];
        media_payload.extend_from_slice(b"MP4_FRAGMENT_BYTES");

        let mut wire = Vec::new();
        encode_ump_varint(UMP_MEDIA_HEADER, &mut wire);
        encode_ump_varint(mh.len() as u32, &mut wire);
        wire.extend_from_slice(&mh);
        encode_ump_varint(UMP_MEDIA, &mut wire);
        encode_ump_varint(media_payload.len() as u32, &mut wire);
        wire.extend_from_slice(&media_payload);
        encode_ump_varint(UMP_MEDIA_END, &mut wire);
        encode_ump_varint(1, &mut wire);
        wire.push(7u8);

        // Feed 1 byte at a time to stress streaming boundary reassembly.
        let mut dec = UmpDecoder::new();
        let mut parts = Vec::new();
        for b in &wire {
            dec.feed(&[*b]);
            while let Some(p) = dec.next_part() {
                parts.push(p);
            }
        }
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].0, UMP_MEDIA_HEADER);
        assert_eq!(extract_header_id_from_media_header(&parts[0].1), Some(7));
        let parsed = parse_media_header(&parts[0].1).unwrap();
        assert_eq!(parsed.itag, 299);
        assert_eq!(parsed.segment_num, 1);
        assert_eq!(parsed.duration_ms, 5000);
        assert_eq!(parts[1].0, UMP_MEDIA);
        assert_eq!(&parts[1].1[1..], b"MP4_FRAGMENT_BYTES");
        assert_eq!(parts[2].0, UMP_MEDIA_END);
        assert_eq!(parts[2].1, vec![7u8]);
    }

    #[test]
    fn encodes_sabr_abr_request_with_po_token_and_formats() {
        let mut ctxs = HashMap::new();
        let active = HashSet::new();
        ctxs.insert(2, b"ctxval".to_vec());
        let body = build_abr_request(
            12_000,
            500,
            b"ustream_cfg",
            b"cinfo_raw",
            Some(b"real_po_token"),
            Some(b"cookie_1"),
            &ctxs,
            &active,
            None,
            None,
        );
        let decoded = pb_decode(&body);
        assert!(decoded.iter().any(|(k, _)| *k == 1)); // ClientAbrState
        assert!(decoded.iter().any(|(k, v)| *k == 5 && matches!(v, PbVal::Bytes(b) if *b == b"ustream_cfg")));
        let sctx = decoded
            .iter()
            .find_map(|(k, v)| match (k, v) {
                (19, PbVal::Bytes(b)) => Some(*b),
                _ => None,
            })
            .unwrap();
        let sctx_fields = pb_decode(sctx);
        assert!(sctx_fields.iter().any(|(k, v)| *k == 2 && matches!(v, PbVal::Bytes(b) if *b == b"real_po_token")));
        assert!(sctx_fields.iter().any(|(k, v)| *k == 3 && matches!(v, PbVal::Bytes(b) if *b == b"cookie_1")));
    }
}
