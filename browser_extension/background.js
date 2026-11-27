const api = typeof browser !== "undefined" ? browser : chrome;
const IS_FIREFOX = api.runtime.getURL("").startsWith("moz-extension://");
const ACTION = api.action || api.browserAction;
const DEFAULT_API = "http://127.0.0.1:17400/api/v1";

const mediaByTab = new Map();
const tabLastUrl = new Map();
const recentMetaByUrl = new Map();
const recentReqHeadersById = new Map();
const recentReqHeadersByUrl = new Map();
const recentReqHeadersByTabHost = new Map();
const recentPostBodiesById = new Map();
const recentPostBodiesByUrl = new Map();
const recentlySent = new Map();
const altHeldByTab = new Map();
const insertHeldByTab = new Map();
const sabrSessionByTab = new Map();
const ytPlayerByTab = new Map();
const lastPoTokenByTab = new Map();
const lastClientInfoByTab = new Map();
let sessionLoadedPromise = null;

function hasSessionStorage() {
  return !!(api.storage && api.storage.session && typeof api.storage.session.get === "function");
}

function serializeMap(m) {
  return [...m.entries()];
}

function saveSessionState() {
  if (!hasSessionStorage()) return;
  try {
    api.storage.session.set({
      velox_sabr_sessions: serializeMap(sabrSessionByTab),
      velox_po_tokens: serializeMap(lastPoTokenByTab),
      velox_client_infos: serializeMap(lastClientInfoByTab),
      velox_yt_players: serializeMap(ytPlayerByTab)
    });
  } catch {}
}

async function ensureSessionLoaded() {
  if (!hasSessionStorage()) return;
  if (!sessionLoadedPromise) {
    sessionLoadedPromise = (async () => {
      try {
        const res = await pCall(api.storage.session, "get", [
          "velox_sabr_sessions",
          "velox_po_tokens",
          "velox_client_infos",
          "velox_yt_players"
        ]);
        if (!res) return;
        for (const [k, v] of res.velox_sabr_sessions || []) {
          if (!sabrSessionByTab.has(k)) sabrSessionByTab.set(k, v);
        }
        for (const [k, v] of res.velox_po_tokens || []) {
          if (!lastPoTokenByTab.has(k)) lastPoTokenByTab.set(k, v);
        }
        for (const [k, v] of res.velox_client_infos || []) {
          if (!lastClientInfoByTab.has(k)) lastClientInfoByTab.set(k, v);
        }
        for (const [k, v] of res.velox_yt_players || []) {
          if (!ytPlayerByTab.has(k)) ytPlayerByTab.set(k, v);
        }
      } catch {}
    })();
  }
  await sessionLoadedPromise;
}
ensureSessionLoaded();

let cachedConfig = {
  monitored_extensions: [
    "3gp", "7z", "aac", "ace", "aif", "apk", "arj", "asf", "avi", "bin", "bz2", "deb", "dmg",
    "exe", "flv", "gz", "gzip", "img", "iso", "lzh", "m4a", "m4v", "mkv", "mov", "mp3", "mp4",
    "mpa", "mpe", "mpeg", "mpg", "msi", "msix", "msu", "ogg", "ogv", "pdf", "plj", "pps", "ppt",
    "pptx", "qt", "rar", "rm", "rmvb", "rpm", "sea", "sit", "sitx", "tar", "tif", "tiff", "wav",
    "webm", "wma", "wmv", "xz", "z", "zip", "zst"
  ],
  excluded_url_patterns: [
    "*.windowsupdate.com*",
    "*update.microsoft.com*",
    "*download.windowsupdate.com*",
    "*dl.delivery.mp.microsoft.com*",
    "*tlu.dl.delivery.mp.microsoft.com*",
    "*msedge.b.tlu.dl.delivery.mp.microsoft.com/filestreamingservice/*",
    "*cdmdownload.adobe.com/firefox/*primetime*",
    "*ciscobinary.openh264.org/*",
    "*internetdownloadmanager.com/updates/*",
    "*youtube.com/s/search/audio/*",
    "*static.ak.fbcdn.net/*.mp3",
    "*static.ak.fbcdn.net/*.ogg",
    "*web.whatsapp.com/res/*.mp3",
    "*ak.imgfarm.com/*/audio/*",
    "*gvt1.com/edgedl/widevine-cdm*",
    "*redirector.gvt1.com/edgedl*",
    "*ad.doubleclick.net*",
    "*googleads.g.doubleclick.net*",
    "*pagead2.googlesyndication.com*",
    "*googlesyndication.com/pagead*",
    "*ocsp.*",
    "*crl.*",
    "http://127.0.0.1:17400/*",
    "http://localhost:17400/*"
  ]
};

const MIME_TO_EXT = {
  "application/zip": "zip",
  "application/x-zip": "zip",
  "application/x-zip-compressed": "zip",
  "application/x-7z-compressed": "7z",
  "application/x-compress-7z": "7z",
  "application/x-rar": "rar",
  "application/x-rar-compressed": "rar",
  "application/vnd.rar": "rar",
  "application/x-tar": "tar",
  "application/gzip": "gz",
  "application/x-gzip": "gz",
  "application/x-gzip-compressed": "gz",
  "application/x-bzip2": "bz2",
  "application/x-xz": "xz",
  "application/x-msdos-program": "exe",
  "application/x-dosexec": "exe",
  "application/x-msi": "msi",
  "application/x-ole-storage": "msi",
  "application/x-apple-diskimage": "dmg",
  "application/vnd.android.package-archive": "apk",
  "application/x-iso9660-image": "iso",
  "application/pdf": "pdf",
  "application/vnd.apple.mpegurl": "m3u8",
  "application/x-mpegurl": "m3u8",
  "application/octet-stream-m3u8": "m3u8",
  "audio/mpegurl": "m3u8",
  "audio/x-mpegurl": "m3u8",
  "video/mpegurl": "m3u8",
  "video/x-mpegurl": "m3u8",
  "application/dash+xml": "mpd",
  "video/vnd.mpeg.dash.mpd": "mpd",
  "application/f4m+xml": "f4m",
  "video/f4m": "f4m",
  "video/f4f": "f4f",
  "application/x-bittorrent": "torrent",
  "application/torrent": "torrent",
  "text/vtt": "vtt",
  "text/srt": "srt",
  "application/x-subrip": "srt",
  "application/ttml+xml": "ttml",
  "application/ttaf+xml": "dfxp",
  "video/mp4": "mp4",
  "video/webm": "webm",
  "video/x-matroska": "mkv",
  "video/quicktime": "mov",
  "video/x-msvideo": "avi",
  "video/x-flv": "flv",
  "flv-application/octet-stream": "flv",
  "video/x-ms-wmv": "wmv",
  "video/x-ms-asf": "asf",
  "video/mp2t": "ts",
  "audio/mp2t": "ts",
  "audio/mpeg": "mp3",
  "audio/mp4": "m4a",
  "audio/mp4a-latm": "m4a",
  "audio/mpeg4-generic": "m4a",
  "audio/flac": "flac",
  "audio/ogg": "ogg",
  "audio/wav": "wav",
  "audio/x-ms-wma": "wma",
  "image/avif": "avif"
};

const YT_ITAG_LABELS = {
  "18": "360p MP4 (Muxed)",
  "22": "720p MP4 (Muxed)",
  "133": "240p MP4",
  "134": "360p MP4",
  "135": "480p MP4",
  "136": "720p MP4",
  "137": "1080p MP4",
  "139": "AAC 48k Audio",
  "140": "AAC 128k Audio",
  "141": "AAC 256k Audio",
  "160": "144p MP4",
  "242": "240p WebM",
  "243": "360p WebM",
  "244": "480p WebM",
  "247": "720p WebM",
  "248": "1080p WebM",
  "249": "Opus 50k Audio",
  "250": "Opus 70k Audio",
  "251": "Opus 160k Audio",
  "271": "1440p WebM",
  "298": "720p60 MP4",
  "299": "1080p60 MP4",
  "302": "720p60 WebM",
  "303": "1080p60 WebM",
  "313": "2160p WebM",
  "394": "144p AV1",
  "395": "240p AV1",
  "396": "360p AV1",
  "397": "480p AV1",
  "398": "720p AV1",
  "399": "1080p AV1",
  "400": "1440p AV1",
  "401": "2160p AV1"
};

const TRANSIENT_STREAM_PARAMS = [
  "range", "rn", "rbuf", "ump", "srfvp", "alr", "seg", "sq", "bytestart", "byteend"
];

const FORBIDDEN_REPLAY_HEADERS = new Set([
  "host",
  "connection",
  "keep-alive",
  "proxy-connection",
  "transfer-encoding",
  "upgrade",
  "te",
  "content-length",
  "range",
  "if-range",
  "if-none-match",
  "if-modified-since",
  "accept-encoding",
  "cache-control",
  "pragma",
  "priority"
]);

function pCall(obj, method, ...args) {
  return new Promise((resolve) => {
    try {
      if (!obj || typeof obj[method] !== "function") {
        resolve(null);
        return;
      }
      if (typeof browser !== "undefined") {
        const ret = obj[method](...args);
        if (ret && typeof ret.then === "function") {
          ret.then(resolve, () => resolve(null));
          return;
        }
      }
      obj[method](...args, (res) => {
        void api.runtime.lastError;
        resolve(res ?? null);
      });
    } catch {
      resolve(null);
    }
  });
}

async function getConfig() {
  const res = (await pCall(api.storage.local, "get", ["autoIntercept", "apiBase"])) || {};
  return {
    autoIntercept: res.autoIntercept !== false,
    apiBase: res.apiBase || DEFAULT_API
  };
}

async function syncRemoteConfig() {
  const { apiBase } = await getConfig();
  try {
    const res = await fetch(`${apiBase}/extension-config`);
    if (res.ok) {
      cachedConfig = await res.json();
    }
  } catch {
    // Keep defaults when desktop app is offline.
  }
}

function wildcardToRegex(pat) {
  const esc = pat.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
  return new RegExp(`^${esc}$`, "i");
}

function isUrlExcluded(url) {
  return (cachedConfig.excluded_url_patterns || []).some((p) => {
    try {
      return wildcardToRegex(p).test(url);
    } catch {
      return false;
    }
  });
}

function extractExt(val) {
  if (!val) return "";
  const clean = String(val).split("?")[0].split("#")[0].trim().toLowerCase();
  const seg = clean.split("/").pop() || "";
  const dot = seg.lastIndexOf(".");
  return dot > 0 && dot < seg.length - 1 ? seg.slice(dot + 1) : "";
}

function hasMonitoredExt(url, filename, ct) {
  const exts = cachedConfig.monitored_extensions || [];
  if (!exts.length) return true;
  const extA = extractExt(filename);
  const extB = extractExt(url);
  const extC = ct ? MIME_TO_EXT[ct.split(";")[0].trim().toLowerCase()] || "" : "";
  return (extA && exts.includes(extA)) || (extB && exts.includes(extB)) || (extC && exts.includes(extC));
}

function decodeRfc2047Word(charset, enc, payload) {
  let bytes;
  const e = (enc || "").toUpperCase();
  if (e === "B") {
    try {
      const bin = atob(payload);
      bytes = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    } catch {
      return null;
    }
  } else if (e === "Q") {
    const out = [];
    for (let i = 0; i < payload.length; i++) {
      const ch = payload[i];
      if (ch === "_") {
        out.push(0x20);
      } else if (ch === "=" && i + 2 < payload.length) {
        const v = parseInt(payload.slice(i + 1, i + 3), 16);
        if (!Number.isNaN(v)) {
          out.push(v);
          i += 2;
          continue;
        }
        out.push(ch.charCodeAt(0));
      } else {
        out.push(ch.charCodeAt(0));
      }
    }
    bytes = new Uint8Array(out);
  } else {
    return null;
  }
  try {
    return new TextDecoder(charset || "utf-8", { fatal: false }).decode(bytes);
  } catch {
    return new TextDecoder("utf-8", { fatal: false }).decode(bytes);
  }
}

function decodeHeaderFilenameValue(s) {
  if (!s) return null;
  let v = String(s).trim().replace(/^["']|["']$/g, "");
  if (!v) return null;
  if (v.includes("=?")) {
    v = v
      .replace(/\?=\s+(?==\?)/g, "?=")
      .replace(/=\?([^?]+)\?([BbQq])\?([^?]*)\?=/g, (m, cs, enc, data) => {
        const d = decodeRfc2047Word(cs, enc, data);
        return d !== null ? d : m;
      });
  }
  return v.trim() || null;
}

function parseDisposition(headers, ctRaw) {
  const h = (headers || []).find((x) => x.name && x.name.toLowerCase() === "content-disposition");
  let isAttachment = false;
  let filename = null;
  if (h && h.value) {
    const raw = h.value;
    isAttachment = /^\s*attachment\b/i.test(raw);
    const starMatch = /filename\*\s*=\s*(?:[^']*''|)([^;\r\n]+)/i.exec(raw);
    if (starMatch) {
      const cleaned = starMatch[1].trim().replace(/^["']|["']$/g, "");
      try {
        filename = decodeURIComponent(cleaned);
      } catch {
        filename = cleaned;
      }
    } else {
      const plainMatch = /filename\s*=\s*(?:"([^"]+)"|([^;\r\n]+))/i.exec(raw);
      if (plainMatch) {
        filename = decodeHeaderFilenameValue(plainMatch[1] || plainMatch[2] || "");
      }
    }
  }
  if (!filename && ctRaw) {
    const ctName = /;\s*name\s*=\s*(?:"([^"]+)"|([^;\r\n]+))/i.exec(ctRaw);
    if (ctName) {
      filename = decodeHeaderFilenameValue(ctName[1] || ctName[2] || "");
    }
  }
  return { isAttachment, filename };
}

function headerValue(headers, targetName) {
  const low = targetName.toLowerCase();
  const hit = (headers || []).find((x) => x.name && x.name.toLowerCase() === low);
  return hit && hit.value ? hit.value : "";
}

function extractReplayHeaders(requestHeaders) {
  const out = {};
  for (const h of requestHeaders || []) {
    if (!h || !h.name || !h.value) continue;
    const low = h.name.toLowerCase();
    if (low.startsWith(":") || FORBIDDEN_REPLAY_HEADERS.has(low)) continue;
    out[h.name] = h.value;
  }
  return out;
}

function extractCustomAuthHeaders(hdrs) {
  const out = {};
  for (const [k, v] of Object.entries(hdrs || {})) {
    const low = k.toLowerCase();
    if (low.startsWith("x-") || low === "authorization") {
      out[k] = v;
    }
  }
  return out;
}

function looksLikeHashOrGenericName(fname) {
  if (!fname) return true;
  const base = String(fname).replace(/\.[^.]+$/, "").trim();
  if (!base) return true;
  if (/^(?:playlist|master|index|manifest|chunklist|stream|video|media|videoplayback|download)$/i.test(base)) {
    return true;
  }
  if (/^[a-f0-9]{20,}$/i.test(base)) return true;
  if (/^[A-Za-z0-9_-]{28,}$/.test(base) && !base.includes(" ")) return true;
  return false;
}

function sanitizeTabTitleFilename(tabTitle, existingName, kind) {
  if (!tabTitle) return existingName || null;
  const stem = String(tabTitle)
    .replace(/^\(\d+\)\s*/, "")
    .replace(/\s*[-–|·]\s*(?:YouTube|TikTok|Vimeo|Instagram|Facebook)\s*$/i, "")
    .replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_")
    .replace(/\s+/g, " ")
    .trim()
    .replace(/^\.+|\.+$/g, "")
    .slice(0, 96);
  if (!stem) return existingName || null;
  const ext =
    extractExt(existingName) ||
    (kind === "hls" || kind === "dash" || kind === "sabr" ? "mp4" : "mp4");
  return `${stem}.${ext}`;
}

function markRecentlySent(url) {
  const now = Date.now();
  recentlySent.set(url, now);
  if (recentlySent.size > 80) {
    for (const [k, ts] of recentlySent) {
      if (now - ts > 6000) recentlySent.delete(k);
    }
  }
}

function wasRecentlySent(url) {
  const ts = recentlySent.get(url);
  return !!ts && Date.now() - ts < 5000;
}

function normalizeStreamUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    for (const p of TRANSIENT_STREAM_PARAMS) {
      u.searchParams.delete(p);
    }
    if (u.hostname.toLowerCase() === "strm.yandex.ru") {
      u.searchParams.delete("t");
      u.searchParams.delete("redundant");
    }
    return u.toString();
  } catch {
    return rawUrl;
  }
}

function getHostnameSafe(u) {
  try {
    return new URL(u).hostname.toLowerCase();
  } catch {
    return "";
  }
}

function isIndividualChunkUrl(rawUrl, ct) {
  const low = rawUrl.toLowerCase().split("?")[0];
  if (low.endsWith(".ts") || low.endsWith(".m4s") || low.endsWith(".cmfv") || low.endsWith(".cmfa")) {
    return true;
  }
  if ((ct || "").toLowerCase() === "video/mp2t") return true;
  return false;
}

function streamDedupKey(cleanUrl, itag, effMime) {
  if (cleanUrl.toLowerCase().includes("videoplayback") && itag) {
    return `yt:${itag}:${effMime}`;
  }
  return cleanUrl;
}

function inferStreamMeta(url, kind, ct, sizeBytes) {
  const uLower = url.toLowerCase();
  const ctLow = (ct || "").toLowerCase();
  let urlMime = "";
  let clen = sizeBytes || 0;
  let itag = "";
  let host = "";
  try {
    const parsed = new URL(url);
    host = parsed.hostname.toLowerCase();
    urlMime = (parsed.searchParams.get("mime") || "").toLowerCase();
    itag = parsed.searchParams.get("itag") || "";
    const pclen = parseInt(parsed.searchParams.get("clen") || "0", 10);
    if (pclen > 0) clen = pclen;
  } catch {}

  const effMime = urlMime || ctLow;
  let mediaRole = "video";
  if (kind === "hls" || kind === "dash") mediaRole = "manifest";
  else if (
    effMime.startsWith("audio/") ||
    /\.(?:m4a|mp3|aac|flac|ogg|wav|weba|opus)(?:$|\?)/i.test(uLower) ||
    uLower.includes("dash_audio") ||
    uLower.includes("audio_only") ||
    /[_-]audio[_.-]/i.test(uLower)
  ) {
    mediaRole = "audio";
  }

  // Universal split-adaptive detection across YouTube, Facebook, Instagram, Reddit, Bilibili, Vimeo, etc.
  const isAdaptiveSplit =
    mediaRole === "video" &&
    ((uLower.includes("videoplayback") && itag !== "18" && itag !== "22") ||
      host.includes("fbcdn.net") ||
      host.includes("cdninstagram.com") ||
      host.includes("v.redd.it") ||
      host.includes("bilivideo.") ||
      host.includes("akamaized.net") ||
      host.includes("vimeocdn.com") ||
      uLower.includes("dash_") ||
      urlMime.startsWith("video/"));

  const fmt =
    kind === "hls"
      ? "HLS"
      : kind === "dash"
      ? "DASH"
      : (MIME_TO_EXT[effMime.split(";")[0].trim()] || extractExt(url) || mediaRole).toUpperCase();
  const sizeHint =
    clen > 1048576
      ? ` · ${(clen / 1048576).toFixed(1)} MB`
      : clen > 10240
      ? ` · ${Math.round(clen / 1024)} KB`
      : "";
  const baseLbl = (itag && YT_ITAG_LABELS[itag]) || (itag ? `${fmt} (#${itag})` : fmt);
  const label = `${baseLbl}${sizeHint}`;

  return {
    mediaRole,
    effMime,
    isAdaptiveSplit,
    clen,
    itag,
    host,
    dedupKey: streamDedupKey(url, itag, effMime),
    label
  };
}

function getPairedTabMedia(tabId) {
  const list = mediaByTab.get(tabId) || [];
  const audioCandidates = list.filter((x) => x.mediaRole === "audio");

  return list.map((item) => {
    const out = { ...item };
    if (item.mediaRole === "video" && !item.audio_url && item.isAdaptiveSplit && audioCandidates.length) {
      // Prefer same-host or same-root-domain audio track first, then codec-compatible fallback.
      const itemHost = item.host || getHostnameSafe(item.url);
      const rootDomain = itemHost.split(".").slice(-2).join(".");
      const sameOriginAudios = audioCandidates.filter((a) => {
        const ah = a.host || getHostnameSafe(a.url);
        return ah === itemHost || (rootDomain && ah.endsWith(rootDomain));
      });
      const pool = sameOriginAudios.length ? sameOriginAudios : audioCandidates;
      const preferWebm = (item.effMime || "").includes("webm");
      const chosenAudio =
        pool.find((a) => (a.effMime || "").includes(preferWebm ? "webm" : "mp4")) || pool[0] || null;
      if (chosenAudio) {
        out.audio_url = chosenAudio.url;
        if (!out.label.includes("+ Audio")) {
          out.label = `${item.label} + Audio`;
        }
      }
    }
    return out;
  });
}

function updateBadgeForTab(tabId, autoIntercept) {
  if (!ACTION) return;
  try {
    if (!autoIntercept) {
      ACTION.setBadgeText({ tabId, text: "OFF" });
      ACTION.setBadgeBackgroundColor({ tabId, color: "#64748b" });
      return;
    }
    const list = mediaByTab.get(tabId) || [];
    ACTION.setBadgeText({ tabId, text: list.length ? String(list.length) : "" });
    if (list.length) {
      ACTION.setBadgeBackgroundColor({ tabId, color: "#2563eb" });
    }
  } catch {
    // ignore closed tabs
  }
}

function clearTabHostHeaders(tabId) {
  const prefix = `${tabId}|`;
  for (const k of recentReqHeadersByTabHost.keys()) {
    if (k.startsWith(prefix)) recentReqHeadersByTabHost.delete(k);
  }
}

function clearTabMedia(tabId) {
  if (tabId < 0) return;
  mediaByTab.delete(tabId);
  ytPlayerByTab.delete(tabId);
  sabrSessionByTab.delete(tabId);
  clearTabHostHeaders(tabId);
  updateBadgeForTab(tabId, true);
}

// ─── Zero-Dependency YouTube SABR Protobuf Sniffer & Quality Builder ─────────

function bytesToB64(u8) {
  if (!u8 || !u8.length) return "";
  let bin = "";
  const chunk = 0x8000;
  for (let i = 0; i < u8.length; i += chunk) {
    bin += String.fromCharCode.apply(null, u8.subarray(i, i + chunk));
  }
  return btoa(bin);
}

function pbReadVarint(u8, state) {
  let lo = 0;
  let hi = 0;
  let shift = 0;
  while (state.pos < u8.length && shift < 64) {
    const b = u8[state.pos++];
    const v = b & 0x7f;
    if (shift < 28) {
      lo |= v << shift;
    } else if (shift === 28) {
      lo |= (v & 0x0f) << 28;
      hi |= v >>> 4;
    } else {
      hi |= v << (shift - 32);
    }
    if ((b & 0x80) === 0) {
      return (hi >>> 0) * 4294967296 + (lo >>> 0);
    }
    shift += 7;
  }
  return null;
}

function pbDecode(u8) {
  const state = { pos: 0 };
  const fields = [];
  while (state.pos < u8.length) {
    const tag = pbReadVarint(u8, state);
    if (tag === null) break;
    const field = Math.floor(tag / 8);
    const wire = tag & 7;
    if (wire === 0) {
      const val = pbReadVarint(u8, state);
      if (val === null) break;
      fields.push({ field, wire, value: val });
    } else if (wire === 1) {
      if (state.pos + 8 > u8.length) break;
      state.pos += 8;
    } else if (wire === 2) {
      const len = pbReadVarint(u8, state);
      if (len === null || state.pos + len > u8.length) break;
      fields.push({ field, wire, value: u8.subarray(state.pos, state.pos + len) });
      state.pos += len;
    } else if (wire === 5) {
      if (state.pos + 4 > u8.length) break;
      state.pos += 4;
    } else {
      break;
    }
  }
  return fields;
}

function parseSabrAbrRequest(u8) {
  const out = {
    ustreamerConfigB64: null,
    clientInfoB64: null,
    poTokenB64: null,
    playbackCookieB64: null,
    sabrContexts: []
  };
  for (const f of pbDecode(u8)) {
    if (f.field === 5 && f.wire === 2 && f.value.length) {
      out.ustreamerConfigB64 = bytesToB64(f.value);
    } else if (f.field === 19 && f.wire === 2 && f.value.length) {
      for (const sf of pbDecode(f.value)) {
        if (sf.field === 1 && sf.wire === 2 && sf.value.length) {
          out.clientInfoB64 = bytesToB64(sf.value);
        } else if (sf.field === 2 && sf.wire === 2 && sf.value.length) {
          out.poTokenB64 = bytesToB64(sf.value);
        } else if (sf.field === 3 && sf.wire === 2 && sf.value.length) {
          out.playbackCookieB64 = bytesToB64(sf.value);
        } else if (sf.field === 5 && sf.wire === 2 && sf.value.length) {
          let ctype = null;
          let cval = null;
          for (const cf of pbDecode(sf.value)) {
            if (cf.field === 1 && cf.wire === 0) ctype = cf.value | 0;
            else if (cf.field === 2 && cf.wire === 2 && cf.value.length) cval = bytesToB64(cf.value);
          }
          if (ctype !== null && cval) {
            out.sabrContexts.push([ctype, cval]);
          }
        }
      }
    }
  }
  return out;
}

function b64ToBytes(b64) {
  if (!b64 || typeof b64 !== "string") return null;
  try {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) {
      out[i] = bin.charCodeAt(i);
    }
    return out;
  } catch {
    return null;
  }
}

function ingestSabrPost(tabId, url, bytes, reqHdrs) {
  if (tabId < 0 || !url || !bytes || !bytes.length) return;
  const parsed = parseSabrAbrRequest(bytes);
  if (parsed.poTokenB64) lastPoTokenByTab.set(tabId, parsed.poTokenB64);
  if (parsed.clientInfoB64) lastClientInfoByTab.set(tabId, parsed.clientInfoB64);

  const isAd = /[?&]ctier=L(?:&|$)/i.test(url);
  const prev = sabrSessionByTab.get(tabId);
  const cleanUrl = stripRnParam(url);

  if (!isAd) {
    sabrSessionByTab.set(tabId, {
      sabrUrl: cleanUrl,
      ustreamerConfigB64: parsed.ustreamerConfigB64 || (prev && !prev.isAd ? prev.ustreamerConfigB64 : null),
      clientInfoB64: parsed.clientInfoB64 || (prev ? prev.clientInfoB64 : null) || lastClientInfoByTab.get(tabId) || null,
      poTokenB64: parsed.poTokenB64 || (prev ? prev.poTokenB64 : null) || lastPoTokenByTab.get(tabId) || null,
      playbackCookieB64: parsed.playbackCookieB64 || (prev && !prev.isAd ? prev.playbackCookieB64 : null),
      sabrContexts: parsed.sabrContexts.length ? parsed.sabrContexts : (prev && !prev.isAd ? prev.sabrContexts : []),
      isAd: false,
      capturedAt: Date.now()
    });
  } else if (prev) {
    if (parsed.poTokenB64) prev.poTokenB64 = parsed.poTokenB64;
    if (parsed.clientInfoB64) prev.clientInfoB64 = parsed.clientInfoB64;
  } else {
    sabrSessionByTab.set(tabId, {
      sabrUrl: null,
      ustreamerConfigB64: null,
      clientInfoB64: parsed.clientInfoB64 || lastClientInfoByTab.get(tabId) || null,
      poTokenB64: parsed.poTokenB64 || lastPoTokenByTab.get(tabId) || null,
      playbackCookieB64: null,
      sabrContexts: [],
      isAd: true,
      capturedAt: Date.now()
    });
  }
  if (reqHdrs) {
    const h = getHostnameSafe(url);
    if (h) {
      const key = `${tabId}|${h}`;
      const cur = recentReqHeadersByTabHost.get(key);
      recentReqHeadersByTabHost.set(key, {
        headers: mergeHeadersCaseInsensitive(cur ? cur.headers : {}, reqHdrs),
        custom: cur ? cur.custom : {},
        ts: Date.now()
      });
    }
  }
  saveSessionState();
  rebuildYouTubeTabMedia(tabId);
}

function stripRnParam(rawUrl) {
  try {
    const u = new URL(rawUrl);
    u.searchParams.delete("rn");
    return u.toString();
  } catch {
    return rawUrl;
  }
}

function fmtSizeShort(bytes) {
  if (!bytes || bytes <= 0) return "";
  if (bytes >= 1073741824) return `${(bytes / 1073741824).toFixed(2)} GB`;
  if (bytes >= 1048576) return `${(bytes / 1048576).toFixed(1)} MB`;
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${bytes} B`;
}

function shortCodecFromMime(mime) {
  const m = /codecs="([^"]+)"/i.exec(mime || "");
  const c = ((m && m[1]) || "").toLowerCase();
  if (c.includes("avc1")) return "H.264";
  if (c.includes("av01")) return "AV1";
  if (c.includes("vp9") || c.includes("vp09")) return "VP9";
  if (c.includes("mp4a")) return "AAC";
  if (c.includes("opus")) return "Opus";
  return (mime || "").toLowerCase().includes("webm") ? "WebM" : "MP4";
}

function ytContainerRank(mime) {
  const low = (mime || "").toLowerCase();
  if (low.includes("mp4") && low.includes("avc1")) return 4;
  if (low.includes("mp4") && low.includes("av01")) return 3;
  if (low.includes("mp4")) return 2;
  return 1;
}

function toSabrFormatSpec(f) {
  if (!f) return null;
  return {
    itag: Number(f.itag) || 0,
    last_modified: parseInt(f.lastModified || "0", 10) || 0,
    xtags: f.xtags || null,
    mime_type: f.mimeType || null,
    content_length: f.contentLength > 0 ? f.contentLength : null,
    width: f.width > 0 ? f.width : null,
    height: f.height > 0 ? f.height : null,
    approx_duration_ms: f.approxDurationMs > 0 ? f.approxDurationMs : null
  };
}

function rebuildYouTubeTabMedia(tabId) {
  if (tabId < 0) return;
  const player = ytPlayerByTab.get(tabId);
  if (!player) return;

  const sess = sabrSessionByTab.get(tabId) || null;
  const sabrUrl = (sess && !sess.isAd && sess.sabrUrl) || player.sabrUrl || "";
  const ustreamerConfigB64 = (sess && !sess.isAd && sess.ustreamerConfigB64) || player.ustreamerConfig || "";
  if (!sabrUrl || !ustreamerConfigB64) return;

  const poTokenB64 = (sess && sess.poTokenB64) || lastPoTokenByTab.get(tabId) || null;
  const clientInfoB64 = (sess && sess.clientInfoB64) || lastClientInfoByTab.get(tabId) || null;
  const playbackCookieB64 = (sess && !sess.isAd && sess.playbackCookieB64) || null;
  const sabrContexts = sess && !sess.isAd && Array.isArray(sess.sabrContexts) ? sess.sabrContexts : [];

  const adaptive = Array.isArray(player.adaptiveFormats) ? player.adaptiveFormats : [];
  const muxed = Array.isArray(player.formats) ? player.formats : [];
  const safeTitle =
    player.safeTitle ||
    String(player.title || "youtube_video")
      .replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_")
      .trim()
      .slice(0, 90) ||
    "youtube_video";

  const audios = adaptive
    .filter((f) => String(f.mimeType || "").toLowerCase().startsWith("audio/"))
    .sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0));
  const bestMp4Audio = audios.find((a) => String(a.mimeType || "").toLowerCase().includes("mp4")) || audios[0] || null;
  const bestWebmAudio = audios.find((a) => String(a.mimeType || "").toLowerCase().includes("webm")) || bestMp4Audio;

  const videos = adaptive
    .filter((f) => String(f.mimeType || "").toLowerCase().startsWith("video/"))
    .sort(
      (a, b) =>
        (b.height || 0) - (a.height || 0) ||
        ytContainerRank(b.mimeType) - ytContainerRank(a.mimeType) ||
        (b.fps || 0) - (a.fps || 0) ||
        (b.bitrate || 0) - (a.bitrate || 0)
    );

  const ytHeaders = {
    Origin: "https://www.youtube.com",
    Referer: "https://www.youtube.com/"
  };
  const items = [];
  const seenResExt = new Set();

  for (const v of videos) {
    const isMp4 = String(v.mimeType || "").toLowerCase().includes("mp4");
    const ext = isMp4 ? "mp4" : "webm";
    const key = `${v.height || 0}p-${ext}`;
    if (seenResExt.has(key)) continue;
    seenResExt.add(key);

    const pairedAudio = isMp4 ? bestMp4Audio : bestWebmAudio;
    const totalLen = (v.contentLength || 0) + ((pairedAudio && pairedAudio.contentLength) || 0);
    const sizeStr = totalLen > 0 ? ` · ${fmtSizeShort(totalLen)}` : "";
    const q = v.qualityLabel || (v.height ? `${v.height}p` : "Video");
    const codec = shortCodecFromMime(v.mimeType);
    const durationMs = v.approxDurationMs || (pairedAudio && pairedAudio.approxDurationMs) || null;

    items.push({
      url: sabrUrl,
      audio_url: null,
      filename: `${safeTitle}.${ext}`,
      headers: ytHeaders,
      mirrors: null,
      kind: "sabr",
      ct: isMp4 ? "video/mp4" : "video/webm",
      mediaRole: "video",
      effMime: isMp4 ? "video/mp4" : "video/webm",
      isAdaptiveSplit: false,
      clen: totalLen,
      host: getHostnameSafe(sabrUrl),
      dedupKey: `yt-sabr:${player.videoId}:${v.itag}`,
      label: `${q} ${ext.toUpperCase()} (${codec})${pairedAudio ? " + Audio" : ""}${sizeStr}`,
      sabr: {
        video_id: player.videoId || "",
        sabr_url: sabrUrl,
        ustreamer_config_b64: ustreamerConfigB64,
        po_token_b64: poTokenB64,
        client_info_b64: clientInfoB64,
        playback_cookie_b64: playbackCookieB64,
        sabr_contexts: sabrContexts,
        video_format: toSabrFormatSpec(v),
        audio_format: toSabrFormatSpec(pairedAudio),
        duration_ms: durationMs
      },
      capturedAt: Date.now()
    });
  }

  for (const m of muxed) {
    if (!m || !m.url) continue;
    const isWebm = String(m.mimeType || "").toLowerCase().includes("webm");
    const ext = isWebm ? "webm" : "mp4";
    const sizeStr = m.contentLength > 0 ? ` · ${fmtSizeShort(m.contentLength)}` : "";
    items.push({
      url: m.url,
      audio_url: null,
      filename: `${safeTitle}.${ext}`,
      headers: ytHeaders,
      mirrors: null,
      kind: "direct",
      ct: isWebm ? "video/webm" : "video/mp4",
      mediaRole: "video",
      effMime: isWebm ? "video/webm" : "video/mp4",
      isAdaptiveSplit: false,
      clen: m.contentLength || 0,
      host: getHostnameSafe(m.url),
      dedupKey: `yt-mux:${player.videoId}:${m.itag}`,
      label: `${m.qualityLabel || "360p"} ${ext.toUpperCase()} (Direct)${sizeStr}`,
      sabr: null,
      capturedAt: Date.now()
    });
  }

  if (bestMp4Audio) {
    const isMp4A = String(bestMp4Audio.mimeType || "").toLowerCase().includes("mp4");
    const ext = isMp4A ? "m4a" : "weba";
    const kbps = Math.round((bestMp4Audio.bitrate || 0) / 1000);
    const sizeStr = bestMp4Audio.contentLength > 0 ? ` · ${fmtSizeShort(bestMp4Audio.contentLength)}` : "";
    items.push({
      url: sabrUrl,
      audio_url: null,
      filename: `${safeTitle}.${ext}`,
      headers: ytHeaders,
      mirrors: null,
      kind: "sabr",
      ct: isMp4A ? "audio/mp4" : "audio/webm",
      mediaRole: "audio",
      effMime: isMp4A ? "audio/mp4" : "audio/webm",
      isAdaptiveSplit: false,
      clen: bestMp4Audio.contentLength || 0,
      host: getHostnameSafe(sabrUrl),
      dedupKey: `yt-sabr-audio:${player.videoId}:${bestMp4Audio.itag}`,
      label: `Audio Only ${ext.toUpperCase()}${kbps ? ` (${kbps} kbps)` : ""}${sizeStr}`,
      sabr: {
        video_id: player.videoId || "",
        sabr_url: sabrUrl,
        ustreamer_config_b64: ustreamerConfigB64,
        po_token_b64: poTokenB64,
        client_info_b64: clientInfoB64,
        playback_cookie_b64: playbackCookieB64,
        sabr_contexts: sabrContexts,
        video_format: null,
        audio_format: toSabrFormatSpec(bestMp4Audio),
        duration_ms: bestMp4Audio.approxDurationMs || null
      },
      capturedAt: Date.now()
    });
  }

  if (player.hlsManifestUrl) {
    items.push({
      url: player.hlsManifestUrl,
      audio_url: null,
      filename: `${safeTitle}.mp4`,
      headers: ytHeaders,
      mirrors: null,
      kind: "hls",
      ct: "application/vnd.apple.mpegurl",
      mediaRole: "manifest",
      effMime: "application/vnd.apple.mpegurl",
      isAdaptiveSplit: false,
      clen: 0,
      host: getHostnameSafe(player.hlsManifestUrl),
      dedupKey: `yt-hls:${player.videoId}`,
      label: "YouTube HLS Live (.m3u8)",
      sabr: null,
      capturedAt: Date.now()
    });
  }

  if (Array.isArray(player.captions)) {
    for (const cap of player.captions.slice(0, 4)) {
      if (!cap || !cap.url) continue;
      items.push({
        url: cap.url,
        audio_url: null,
        filename: `${safeTitle}.${cap.lang || "sub"}.vtt`,
        headers: ytHeaders,
        mirrors: null,
        kind: "direct",
        ct: "text/vtt",
        mediaRole: "subtitle",
        effMime: "text/vtt",
        isAdaptiveSplit: false,
        clen: 0,
        host: getHostnameSafe(cap.url),
        dedupKey: `yt-sub:${player.videoId}:${cap.lang}`,
        label: `Subtitles — ${cap.name || cap.lang} (.vtt)`,
        sabr: null,
        capturedAt: Date.now()
      });
    }
  }

  mediaByTab.set(tabId, items);
  updateBadgeForTab(tabId, true);
  pCall(api.tabs, "sendMessage", tabId, {
    type: "veloxTabMedia",
    items: getPairedTabMedia(tabId)
  });
}

function setupMenus() {
  if (!api.contextMenus) return;
  api.contextMenus.removeAll(() => {
    void api.runtime.lastError;
    api.contextMenus.create({
      id: "velox-send-link",
      title: "Download with VeloxDM",
      contexts: ["link", "video", "audio", "image"]
    });
    api.contextMenus.create({
      id: "velox-send-selected",
      title: "Download selected links with VeloxDM",
      contexts: ["selection"]
    });
    api.contextMenus.create({
      id: "velox-grab-page",
      title: "Grab all links on this page with VeloxDM",
      contexts: ["page"]
    });
  });
}

api.runtime.onInstalled.addListener(async () => {
  setupMenus();
  const res = (await pCall(api.storage.local, "get", ["autoIntercept", "apiBase"])) || {};
  if (res.autoIntercept === undefined) await pCall(api.storage.local, "set", { autoIntercept: true });
  if (!res.apiBase) await pCall(api.storage.local, "set", { apiBase: DEFAULT_API });
  syncRemoteConfig();
});

api.runtime.onStartup.addListener(() => {
  setupMenus();
  syncRemoteConfig();
});

async function gatherCookiesHeader(url, refererUrl) {
  const byName = new Map();
  const urls = [url];
  if (refererUrl && /^https?:\/\//i.test(refererUrl) && refererUrl !== url) {
    urls.push(refererUrl);
  }
  for (const target of urls) {
    const cookies = await pCall(api.cookies, "getAll", { url: target });
    if (Array.isArray(cookies)) {
      for (const c of cookies) {
        if (c && c.name && !byName.has(c.name)) {
          byName.set(c.name, c.value);
        }
      }
    }
  }
  if (!byName.size) return null;
  return [...byName.entries()].map(([k, v]) => `${k}=${v}`).join("; ");
}

function mergeHeadersCaseInsensitive(base, overlay) {
  const result = {};
  const seen = new Map();
  const put = (obj) => {
    for (const [k, v] of Object.entries(obj || {})) {
      if (!k || v === undefined || v === null || String(v).trim() === "") continue;
      const low = k.toLowerCase();
      if (seen.has(low)) {
        delete result[seen.get(low)];
      }
      seen.set(low, k);
      result[k] = String(v);
    }
  };
  put(base);
  put(overlay);
  return result;
}

async function sendToVelox(payload, senderTabId = -1) {
  const { apiBase } = await getConfig();
  let tid = senderTabId;
  if (tid < 0) {
    const activeTabs = await pCall(api.tabs, "query", { active: true, currentWindow: true });
    if (activeTabs && activeTabs[0]) tid = activeTabs[0].id;
  }

  const cachedReq =
    recentReqHeadersByUrl.get(payload.url) ||
    recentReqHeadersByUrl.get(normalizeStreamUrl(payload.url)) ||
    null;
  const targetHost = getHostnameSafe(payload.url);
  const hostEntry = tid >= 0 && targetHost ? recentReqHeadersByTabHost.get(`${tid}|${targetHost}`) : null;

  // Replay exact browser wire headers captured by onSendHeaders (never let guessed top-frame
  // fallbacks overwrite genuine iframe Referer/Origin, and include host-level custom X-* headers
  // such as X-Client-Env observed on sibling playlist/chunk requests).
  let headers = mergeHeadersCaseInsensitive(hostEntry ? hostEntry.headers : {}, payload.headers || {});
  if (cachedReq && cachedReq.headers) {
    headers = mergeHeadersCaseInsensitive(headers, cachedReq.headers);
  }
  if (hostEntry && hostEntry.custom) {
    headers = mergeHeadersCaseInsensitive(hostEntry.custom, headers);
  }
  const referer = headers.Referer || headers.referer || "";
  if (referer && !headers.Origin && !headers.origin) {
    try {
      headers.Origin = new URL(referer).origin;
    } catch {}
  }

  await ensureSessionLoaded();
  kickRelayWorker();

  // Enrich SABR session from latest captured POST (and wake tab page_hook cache if missing).
  let sabrSpec = payload.sabr ? { ...payload.sabr } : null;
  if (sabrSpec) {
    let sess = tid >= 0 ? sabrSessionByTab.get(tid) : null;
    if (tid >= 0 && (!sabrSpec.po_token_b64 || !sess || sess.isAd || !sess.sabrUrl)) {
      await pCall(api.tabs, "sendMessage", tid, { type: "rescanYt" });
      await new Promise((r) => setTimeout(r, 260));
      sess = sabrSessionByTab.get(tid);
    }
    if (!sabrSpec.po_token_b64) {
      sabrSpec.po_token_b64 = (sess && sess.poTokenB64) || (tid >= 0 ? lastPoTokenByTab.get(tid) : null) || null;
    }
    if (!sabrSpec.client_info_b64) {
      sabrSpec.client_info_b64 = (sess && sess.clientInfoB64) || (tid >= 0 ? lastClientInfoByTab.get(tid) : null) || null;
    }
    if (!sabrSpec.playback_cookie_b64 && sess && !sess.isAd && sess.playbackCookieB64) {
      sabrSpec.playback_cookie_b64 = sess.playbackCookieB64;
    }
    if ((!sabrSpec.sabr_contexts || !sabrSpec.sabr_contexts.length) && sess && !sess.isAd && Array.isArray(sess.sabrContexts)) {
      sabrSpec.sabr_contexts = sess.sabrContexts;
    }
    if (sess && !sess.isAd && sess.sabrUrl) {
      sabrSpec.sabr_url = sess.sabrUrl;
    }
    headers.Origin = "https://www.youtube.com";
    headers.Referer = "https://www.youtube.com/";
  }

  // Strip fragment (#...) except hash-bang (#!) single-page app routes (mirrors IDM ec()).
  const rawTargetUrl = String(payload.url || "");
  const hashIdx = rawTargetUrl.indexOf("#");
  const cleanTargetUrl =
    hashIdx > 0 && rawTargetUrl[hashIdx + 1] !== "!" ? rawTargetUrl.slice(0, hashIdx) : rawTargetUrl;

  const isMediaPayload = Boolean(
    sabrSpec ||
      payload.kind === "hls" ||
      payload.kind === "dash" ||
      payload.mediaRole === "video" ||
      payload.mediaRole === "audio" ||
      payload.mediaRole === "manifest" ||
      (payload.ct && (/^(?:video|audio)\//i.test(payload.ct) || /mpegurl|dash\+xml/i.test(payload.ct))) ||
      /\.(?:mp4|webm|mkv|avi|mov|wmv|m4v|flv|ts|m4a|mp3|aac|flac|opus|ogg|wav)(?:$|\?)/i.test(cleanTargetUrl)
  );

  // Resolve clean top-level tab title when an embedded player iframe only has a hex-hash filename.
  let finalFilename = payload.filename || null;
  if (tid >= 0 && isMediaPayload && looksLikeHashOrGenericName(finalFilename)) {
    const tab = await pCall(api.tabs, "get", tid);
    if (tab && tab.title) {
      finalFilename = sanitizeTabTitleFilename(tab.title, finalFilename, sabrSpec ? "sabr" : payload.kind);
    }
  }

  const hasCookie = Object.keys(headers).some((k) => k.toLowerCase() === "cookie");
  if (!hasCookie) {
    const cookieHeader = await gatherCookiesHeader(payload.url, referer);
    if (cookieHeader) headers.Cookie = cookieHeader;
  }
  const hasUa = Object.keys(headers).some((k) => k.toLowerCase() === "user-agent");
  if (!hasUa && navigator.userAgent) headers["User-Agent"] = navigator.userAgent;

  const postEntry =
    payload.post_body
      ? { method: payload.method || "POST", post_body: payload.post_body, contentType: null }
      : recentPostBodiesByUrl.get(cleanTargetUrl) ||
        recentPostBodiesByUrl.get(rawTargetUrl) ||
        null;
  const effMethod = payload.method || (postEntry ? postEntry.method : null);
  const effPostBody = payload.post_body || (postEntry ? postEntry.post_body : null);
  if (postEntry && postEntry.contentType && !Object.keys(headers).some((k) => k.toLowerCase() === "content-type")) {
    headers["Content-Type"] = postEntry.contentType;
  }

  const body = {
    url: (sabrSpec && sabrSpec.sabr_url) || cleanTargetUrl,
    audio_url: payload.audio_url || null,
    filename: finalFilename,
    headers,
    kind: sabrSpec ? "sabr" : payload.kind || null,
    mirrors: payload.mirrors || null,
    sabr: sabrSpec,
    method: effMethod,
    post_body: effPostBody,
    prompt_confirm: payload.prompt_confirm !== false,
    start_immediately: payload.prompt_confirm === false
  };

  try {
    const res = await fetch(`${apiBase}/downloads`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body)
    });
    if (res.ok) {
      markRecentlySent(cleanTargetUrl);
      return true;
    }
  } catch {
    // Fall back to Native Messaging host (auto-wakes VeloxDM if offline)
  }

  try {
    const resp = await pCall(api.runtime, "sendNativeMessage", "com.veloxdm.host", body);
    if (resp && resp.ok) {
      markRecentlySent(payload.url);
      return true;
    }
  } catch {
    // Host not registered yet
  }
  return false;
}

async function inspectPageStreamsInVelox(tabId, pageUrl) {
  const { apiBase } = await getConfig();
  const headers = {};
  const cookieHeader = await gatherCookiesHeader(pageUrl, null);
  if (cookieHeader) headers.Cookie = cookieHeader;
  if (navigator.userAgent) headers["User-Agent"] = navigator.userAgent;
  headers.Referer = pageUrl;

  try {
    const res = await fetch(`${apiBase}/streams/inspect`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ url: pageUrl, headers })
    });
    if (res.ok) {
      const variants = await res.json();
      if (Array.isArray(variants)) {
        for (const v of variants) {
          recordMediaForTab(tabId, {
            url: v.url,
            audio_url: v.audio_url || null,
            kind: v.kind || "direct",
            label: v.label || "",
            filename: v.filename || null,
            headers: v.headers || null,
            mirrors: v.mirrors || null,
            clen: v.filesize || 0,
            ct: ""
          });
        }
      }
    }
  } catch {
    // Daemon offline or blocked page
  }
  return getPairedTabMedia(tabId);
}

async function grabPageToVelox(pageUrl) {
  const { apiBase } = await getConfig();
  try {
    const r = await fetch(`${apiBase}/grab`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ url: pageUrl, depth: 0, same_origin_only: true })
    });
    if (r.ok) {
      const assets = await r.json();
      for (const a of assets.slice(0, 25)) {
        await sendToVelox({
          url: a.url,
          filename: a.filename,
          headers: { Referer: pageUrl },
          prompt_confirm: false
        });
      }
      return true;
    }
  } catch {
    // ignore when daemon offline
  }
  return false;
}

api.contextMenus.onClicked.addListener(async (info, tab) => {
  const tabUrl = tab && tab.url ? tab.url : "";
  if (info.menuItemId === "velox-grab-page" && tabUrl) {
    await grabPageToVelox(tabUrl);
    return;
  }
  if (info.menuItemId === "velox-send-selected" && tab && tab.id >= 0) {
    const resp = await pCall(api.tabs, "sendMessage", tab.id, { type: "getSelectedLinks" });
    const links = (resp && resp.links) || [];
    for (const url of links.slice(0, 40)) {
      await sendToVelox({ url, headers: tabUrl ? { Referer: tabUrl } : {} });
    }
    return;
  }
  const url = info.linkUrl || info.srcUrl;
  if (!url) return;
  await sendToVelox({
    url,
    headers: tabUrl ? { Referer: tabUrl } : {}
  });
});

function recordMediaForTab(tabId, item) {
  if (tabId < 0 || !item || !item.url || isUrlExcluded(item.url)) return;
  const cleanUrl = normalizeStreamUrl(item.url);
  const meta = inferStreamMeta(cleanUrl, item.kind || "direct", item.ct || "", item.clen || 0);
  const list = mediaByTab.get(tabId) || [];

  // Suppress tiny individual .ts/.m4s segment spam once a parent HLS/DASH manifest is captured.
  const hasManifest = list.some((x) => x.mediaRole === "manifest");
  if (hasManifest && meta.mediaRole !== "manifest" && isIndividualChunkUrl(cleanUrl, item.ct)) {
    return;
  }
  if (meta.mediaRole !== "manifest" && meta.clen > 0 && meta.clen < 32 * 1024 && !cleanUrl.includes("videoplayback")) {
    return;
  }

  const label = item.label || meta.label;
  const cachedReq =
    recentReqHeadersByUrl.get(item.url) || recentReqHeadersByUrl.get(cleanUrl) || null;
  const mergedHeaders = mergeHeadersCaseInsensitive(
    cachedReq ? cachedReq.headers : {},
    item.headers || {}
  );

  const existingIdx = list.findIndex((x) => x.dedupKey === meta.dedupKey || x.url === cleanUrl);
  const entry = {
    url: cleanUrl,
    audio_url: item.audio_url || null,
    filename: item.filename || null,
    headers: Object.keys(mergedHeaders).length ? mergedHeaders : null,
    mirrors: item.mirrors || null,
    kind: item.kind || "direct",
    ct: item.ct || "",
    mediaRole: meta.mediaRole,
    effMime: meta.effMime,
    isAdaptiveSplit: meta.isAdaptiveSplit,
    clen: meta.clen,
    host: meta.host,
    dedupKey: meta.dedupKey,
    label,
    capturedAt: Date.now()
  };

  if (existingIdx >= 0) {
    const prev = list[existingIdx];
    list[existingIdx] = {
      ...prev,
      ...entry,
      audio_url: entry.audio_url || prev.audio_url,
      filename: entry.filename || prev.filename,
      headers: mergeHeadersCaseInsensitive(prev.headers || {}, entry.headers || {}),
      label: item.label || prev.label || entry.label,
      clen: Math.max(entry.clen || 0, prev.clen || 0)
    };
  } else {
    if (entry.mediaRole === "manifest") {
      list.unshift(entry);
    } else if (entry.mediaRole === "video") {
      const insertAt = list.findIndex((x) => x.mediaRole !== "manifest");
      if (insertAt < 0) list.push(entry);
      else list.splice(insertAt, 0, entry);
    } else {
      list.push(entry);
    }
    if (list.length > 35) list.pop();
  }

  mediaByTab.set(tabId, list);
  updateBadgeForTab(tabId, true);
  pCall(api.tabs, "sendMessage", tabId, {
    type: "veloxTabMedia",
    items: getPairedTabMedia(tabId)
  });
}

// Universal IDM Core: capture exact browser request headers (Referer, Origin, Cookie, Auth, UA)
// on EVERY outgoing request so VeloxDM replays identical headers for ANY site or iframe CDN.
function registerSendHeadersListener() {
  const onSend = (details) => {
    if (!details || details.tabId < 0 || !details.url || isUrlExcluded(details.url)) return;
    const captured = extractReplayHeaders(details.requestHeaders);
    if (!Object.keys(captured).length) return;
    const now = Date.now();
    recentReqHeadersById.set(details.requestId, { headers: captured, ts: now });
    recentReqHeadersByUrl.set(details.url, { headers: captured, ts: now });
    const norm = normalizeStreamUrl(details.url);
    if (norm !== details.url) {
      recentReqHeadersByUrl.set(norm, { headers: captured, ts: now });
    }
    if (details.type === "xmlhttprequest" || details.type === "media" || details.type === "other") {
      const host = getHostnameSafe(details.url);
      if (host) {
        const key = `${details.tabId}|${host}`;
        const prev = recentReqHeadersByTabHost.get(key);
        const custom = extractCustomAuthHeaders(captured);
        recentReqHeadersByTabHost.set(key, {
          headers: mergeHeadersCaseInsensitive(prev ? prev.headers : {}, captured),
          custom: mergeHeadersCaseInsensitive(prev ? prev.custom : {}, custom),
          ts: now
        });
      }
    }
    if (recentReqHeadersById.size > 300) {
      const cutoff = now - 45000;
      for (const [k, v] of recentReqHeadersById) {
        if (v.ts < cutoff) recentReqHeadersById.delete(k);
      }
    }
    if (recentReqHeadersByUrl.size > 300) {
      const cutoff = now - 60000;
      for (const [k, v] of recentReqHeadersByUrl) {
        if (v.ts < cutoff) recentReqHeadersByUrl.delete(k);
      }
    }
  };
  try {
    api.webRequest.onSendHeaders.addListener(
      onSend,
      { urls: ["<all_urls>"] },
      IS_FIREFOX ? ["requestHeaders"] : ["requestHeaders", "extraHeaders"]
    );
  } catch {
    try {
      api.webRequest.onSendHeaders.addListener(onSend, { urls: ["<all_urls>"] }, ["requestHeaders"]);
    } catch {}
  }
}
registerSendHeadersListener();

function registerSabrRequestListener() {
  if (!api.webRequest || !api.webRequest.onBeforeRequest) return;
  try {
    api.webRequest.onBeforeRequest.addListener(
      (details) => {
        if (!details || details.tabId < 0 || details.method !== "POST" || !details.url) return;
        const reqBody = details.requestBody;
        if (!reqBody) return;

        // 1. YouTube SABR binary UMP telemetry capture
        if (details.url.includes("googlevideo.com/videoplayback") && details.url.includes("sabr=1")) {
          const rawParts = reqBody.raw;
          if (!Array.isArray(rawParts) || !rawParts.length) return;
          let totalLen = 0;
          for (const p of rawParts) {
            if (p && p.bytes) totalLen += p.bytes.byteLength;
          }
          if (totalLen <= 0 || totalLen > 256 * 1024) return;
          const merged = new Uint8Array(totalLen);
          let offset = 0;
          for (const p of rawParts) {
            if (p && p.bytes) {
              const view = new Uint8Array(p.bytes);
              merged.set(view, offset);
              offset += view.length;
            }
          }
          ingestSabrPost(details.tabId, details.url, merged, null);
          return;
        }

        // 2. General IDM-style POST form / report export request capture
        if (
          details.type !== "main_frame" &&
          details.type !== "sub_frame" &&
          details.type !== "other" &&
          details.type !== "xmlhttprequest"
        ) {
          return;
        }
        let serializedBody = null;
        let contentType = null;
        if (reqBody.formData && typeof reqBody.formData === "object") {
          const params = new URLSearchParams();
          for (const [k, vals] of Object.entries(reqBody.formData)) {
            for (const v of Array.isArray(vals) ? vals : [vals]) {
              params.append(k, String(v));
            }
          }
          serializedBody = params.toString();
          contentType = "application/x-www-form-urlencoded";
        } else if (Array.isArray(reqBody.raw) && reqBody.raw.length) {
          let totalLen = 0;
          for (const p of reqBody.raw) {
            if (p && p.bytes) totalLen += p.bytes.byteLength;
          }
          if (totalLen > 0 && totalLen <= 128 * 1024) {
            const merged = new Uint8Array(totalLen);
            let offset = 0;
            for (const p of reqBody.raw) {
              if (p && p.bytes) {
                const view = new Uint8Array(p.bytes);
                merged.set(view, offset);
                offset += view.length;
              }
            }
            try {
              serializedBody = new TextDecoder("utf-8", { fatal: false }).decode(merged);
            } catch {}
          }
        }
        if (serializedBody) {
          const entry = { method: "POST", post_body: serializedBody, contentType, ts: Date.now() };
          recentPostBodiesById.set(details.requestId, entry);
          recentPostBodiesByUrl.set(details.url, entry);
          if (recentPostBodiesByUrl.size > 120) {
            const cutoff = Date.now() - 45000;
            for (const [k, v] of recentPostBodiesByUrl) {
              if (v.ts < cutoff) recentPostBodiesByUrl.delete(k);
            }
          }
        }
      },
      { urls: ["<all_urls>"] },
      ["requestBody"]
    );
  } catch {
    // ignore if browser restricts requestBody
  }
}
registerSabrRequestListener();

// Propagate request headers and POST bodies across HTTP 301/302/307 redirects (mirrors IDM CRedirectsHistory).
if (api.webRequest && api.webRequest.onBeforeRedirect) {
  api.webRequest.onBeforeRedirect.addListener(
    (details) => {
      if (!details || details.tabId < 0 || !details.redirectUrl) return;
      const now = Date.now();
      const hdrEntry = recentReqHeadersById.get(details.requestId) || recentReqHeadersByUrl.get(details.url);
      if (hdrEntry && hdrEntry.headers) {
        recentReqHeadersByUrl.set(details.redirectUrl, { headers: hdrEntry.headers, ts: now });
      }
      const postEntry = recentPostBodiesById.get(details.requestId) || recentPostBodiesByUrl.get(details.url);
      if (postEntry) {
        recentPostBodiesByUrl.set(details.redirectUrl, { ...postEntry, ts: now });
      }
    },
    { urls: ["<all_urls>"] }
  );
}

// Track headers, sniff streams universally across all sites, and block-handoff downloads in Firefox MV2.
const headerExtra = IS_FIREFOX ? ["blocking", "responseHeaders"] : ["responseHeaders"];
api.webRequest.onHeadersReceived.addListener(
  (details) => {
    if (details.tabId < 0 || isUrlExcluded(details.url)) return;
    if (details.statusCode && details.statusCode !== 200 && details.statusCode !== 206) return;

    const ctRaw = headerValue(details.responseHeaders, "content-type");
    const ct = ctRaw.split(";")[0].trim().toLowerCase();
    const { isAttachment, filename } = parseDisposition(details.responseHeaders, ctRaw);
    const crRaw = headerValue(details.responseHeaders, "content-range");
    const crMatch = /\/(\d+)\s*$/.exec(crRaw);
    const clen =
      (crMatch ? parseInt(crMatch[1], 10) : 0) ||
      parseInt(headerValue(details.responseHeaders, "content-length") || "0", 10) ||
      0;
    const u = details.url.toLowerCase();
    const reqEntry = recentReqHeadersById.get(details.requestId);
    const reqHeaders = reqEntry ? reqEntry.headers : null;

    recentMetaByUrl.set(details.url, { ct, isAttachment, filename, clen, reqHeaders, ts: Date.now() });
    if (recentMetaByUrl.size > 160) {
      const cutoff = Date.now() - 20000;
      for (const [k, v] of recentMetaByUrl) {
        if (v.ts < cutoff) recentMetaByUrl.delete(k);
      }
    }

    // 1. Universal media stream sniffer across all sites (HLS, DASH, MP4, WebM, TikTok, YT, FB, IG, Reddit, etc.).
    // Skip raw YouTube SABR/UMP POST segments — handled cleanly by registerSabrRequestListener + ytPlayerData.
    const isYtSabrSegment =
      ct.includes("vnd.yt-ump") ||
      (u.includes("/videoplayback?") && (u.includes("sabr=1") || ytPlayerByTab.has(details.tabId)));
    let streamKind = null;
    if (isYtSabrSegment) {
      streamKind = null;
    } else if (u.includes(".m3u8") || ct.includes("mpegurl")) {
      streamKind = "hls";
    } else if (u.includes(".mpd") || ct.includes("dash+xml")) {
      streamKind = "dash";
    } else if (
      ct.startsWith("video/") ||
      ct.startsWith("audio/") ||
      u.includes("/videoplayback?") ||
      (u.includes("/video/tos/") && (clen === 0 || clen > 48 * 1024)) ||
      ((ct === "application/octet-stream" || ct === "binary/octet-stream" || ct === "") &&
        /\.(?:mp4|webm|mkv|avi|mov|wmv|m4v|flv|m4a|mp3|aac|flac|opus|ogg|wav)(?:$|\?)/i.test(u) &&
        (clen === 0 || clen > 64 * 1024))
    ) {
      streamKind = "direct";
    }

    if (streamKind) {
      recordMediaForTab(details.tabId, {
        url: details.url,
        kind: streamKind,
        ct,
        clen,
        filename: filename || null,
        headers: reqHeaders
      });
    }

    // 2. Firefox blocking download handoff (Firefox lacks downloads.onDeterminingFilename).
    if (
      IS_FIREFOX &&
      (details.method === "GET" || details.method === "POST") &&
      (details.type === "main_frame" || details.type === "sub_frame" || details.type === "other")
    ) {
      if (altHeldByTab.get(details.tabId)) return;
      const forceInsert = !!insertHeldByTab.get(details.tabId);
      if (!forceInsert && ct === "text/html" && !isAttachment) return;
      if (!forceInsert && ct.startsWith("image/") && !isAttachment) return;
      if (wasRecentlySent(details.url)) return;

      const isBinaryMime =
        ct === "application/octet-stream" ||
        (!!MIME_TO_EXT[ct] && MIME_TO_EXT[ct] !== "m3u8" && MIME_TO_EXT[ct] !== "mpd");
      const shouldCatch =
        forceInsert ||
        isAttachment ||
        (details.method === "GET" &&
          (clen === 0 || clen >= 64 * 1024) &&
          (isBinaryMime || hasMonitoredExt(details.url, filename, ct)));
      if (!shouldCatch) return;

      const postEntry =
        details.method === "POST"
          ? recentPostBodiesById.get(details.requestId) || recentPostBodiesByUrl.get(details.url)
          : null;

      return (async () => {
        const { autoIntercept } = await getConfig();
        if (!autoIntercept) return {};
        const tab = await pCall(api.tabs, "get", details.tabId);
        const hdrs = mergeHeadersCaseInsensitive(
          reqHeaders || {},
          tab && tab.url ? { Referer: tab.url } : {}
        );
        if (postEntry && postEntry.contentType && !Object.keys(hdrs).some((k) => k.toLowerCase() === "content-type")) {
          hdrs["Content-Type"] = postEntry.contentType;
        }
        const ok = await sendToVelox({
          url: details.url,
          filename: filename || null,
          headers: hdrs,
          method: postEntry ? "POST" : null,
          post_body: postEntry ? postEntry.post_body : null
        });
        if (!ok) return {};
        if (details.type === "main_frame") {
          let host = "";
          try {
            host = new URL(details.url).hostname;
          } catch {}
          return {
            redirectUrl: api.runtime.getURL(`captured.html?host=${encodeURIComponent(host)}&autoclose=1`)
          };
        }
        return { cancel: true };
      })();
    }
  },
  { urls: ["<all_urls>"] },
  headerExtra
);

async function handleDownloadIntercept(item) {
  const { autoIntercept } = await getConfig();
  if (!autoIntercept) return false;
  // Respect IDM-style Alt-key bypass and Insert-key force-intercept on active tab.
  const activeTabs = await pCall(api.tabs, "query", { active: true, currentWindow: true });
  const activeTabId = activeTabs && activeTabs[0] ? activeTabs[0].id : -1;
  if (activeTabId >= 0 && altHeldByTab.get(activeTabId)) return false;
  const forceInsert = activeTabId >= 0 && !!insertHeldByTab.get(activeTabId);

  const targetUrl = item.finalUrl || item.url;
  if (!targetUrl || (!targetUrl.startsWith("http://") && !targetUrl.startsWith("https://") && !targetUrl.startsWith("ftp://"))) {
    return false;
  }
  if (wasRecentlySent(targetUrl) || (!forceInsert && isUrlExcluded(targetUrl))) return false;

  const meta = recentMetaByUrl.get(targetUrl) || recentMetaByUrl.get(item.url) || {};
  const postEntry = recentPostBodiesByUrl.get(targetUrl) || recentPostBodiesByUrl.get(item.url) || null;
  const fname = item.filename || meta.filename || "";
  const ct = item.mime || meta.ct || "";
  const totalBytes = item.totalBytes > 0 ? item.totalBytes : meta.clen || 0;

  if (!forceInsert && totalBytes > 0 && totalBytes < 64 * 1024 && !meta.isAttachment) return false;
  if (!forceInsert && !meta.isAttachment && !hasMonitoredExt(targetUrl, fname, ct) && totalBytes <= 0) return false;

  const hdrs = mergeHeadersCaseInsensitive(
    meta.reqHeaders || {},
    item.referrer ? { Referer: item.referrer } : {}
  );
  if (postEntry && postEntry.contentType && !Object.keys(hdrs).some((k) => k.toLowerCase() === "content-type")) {
    hdrs["Content-Type"] = postEntry.contentType;
  }
  const ok = await sendToVelox({
    url: targetUrl,
    filename: fname || null,
    headers: hdrs,
    method: postEntry ? postEntry.method : null,
    post_body: postEntry ? postEntry.post_body : null
  });
  if (ok) {
    await pCall(api.downloads, "cancel", item.id);
    await pCall(api.downloads, "erase", { id: item.id });
    return true;
  }
  return false;
}

if (api.downloads && api.downloads.onDeterminingFilename) {
  api.downloads.onDeterminingFilename.addListener((item, _suggest) => {
    handleDownloadIntercept(item);
  });
} else if (api.downloads && api.downloads.onCreated) {
  api.downloads.onCreated.addListener((item) => {
    handleDownloadIntercept(item);
  });
}

const autoInspectedByTab = new Map();

function isAutoInspectVideoPage(rawUrl) {
  if (!rawUrl || !/^https?:\/\//i.test(rawUrl)) return false;
  // Note: YouTube uses live browser SABR capture (ytPlayerData + webRequest POST) instead of
  // PO-token-less Android InnerTube inspection so high-res videos (>20 MB) never hit HTTP 403.
  return /(?:vimeo\.com\/\d+|dailymotion\.com\/video\/|reddit\.com\/r\/[^/]+\/comments\/)/i.test(rawUrl);
}

function maybeAutoInspectTab(tabId, pageUrl) {
  if (tabId < 0 || !isAutoInspectVideoPage(pageUrl)) return;
  const key = pageUrl.split("#")[0];
  if (autoInspectedByTab.get(tabId) === key) return;
  autoInspectedByTab.set(tabId, key);
  inspectPageStreamsInVelox(tabId, pageUrl);
}

api.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  if (changeInfo && changeInfo.url) {
    const prev = tabLastUrl.get(tabId);
    const nextBase = changeInfo.url.split("#")[0];
    if (prev && prev !== nextBase) {
      clearTabMedia(tabId);
      autoInspectedByTab.delete(tabId);
    }
    tabLastUrl.set(tabId, nextBase);
    maybeAutoInspectTab(tabId, changeInfo.url);
  } else if (changeInfo && changeInfo.status === "complete" && tab && tab.url) {
    maybeAutoInspectTab(tabId, tab.url);
  }
});

api.tabs.onRemoved.addListener((tabId) => {
  mediaByTab.delete(tabId);
  tabLastUrl.delete(tabId);
  autoInspectedByTab.delete(tabId);
  altHeldByTab.delete(tabId);
  insertHeldByTab.delete(tabId);
  sabrSessionByTab.delete(tabId);
  ytPlayerByTab.delete(tabId);
  lastPoTokenByTab.delete(tabId);
  lastClientInfoByTab.delete(tabId);
  clearTabHostHeaders(tabId);
  saveSessionState();
});

api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || !msg.type) return false;
  if (msg.type === "altKeyState") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    if (tid >= 0) altHeldByTab.set(tid, !!msg.pressed);
    return false;
  }
  if (msg.type === "insertKeyState") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    if (tid >= 0) insertHeldByTab.set(tid, !!msg.pressed);
    return false;
  }
  if (msg.type === "forceInterceptClick" && msg.url) {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    if (wasRecentlySent(msg.url)) {
      sendResponse({ ok: true });
      return true;
    }
    const hdrs = msg.referrer ? { Referer: msg.referrer } : {};
    sendToVelox(
      {
        url: msg.url,
        filename: msg.filename || null,
        headers: hdrs
      },
      tid
    ).then((ok) => sendResponse({ ok }));
    return true;
  }
  if (msg.type === "spaNavigated") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    if (tid >= 0) {
      const nextBase = String(msg.url || "").split("#")[0];
      if (tabLastUrl.get(tid) !== nextBase) {
        tabLastUrl.set(tid, nextBase);
        clearTabMedia(tid);
        autoInspectedByTab.delete(tid);
      }
      maybeAutoInspectTab(tid, msg.url);
    }
    sendResponse({ ok: true });
    return true;
  }
  if (msg.type === "getTabMedia") {
    sendResponse({ items: getPairedTabMedia(msg.tabId) });
    return true;
  }
  if (msg.type === "getTabMediaSelf") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    sendResponse({ items: getPairedTabMedia(tid) });
    return true;
  }
  if (msg.type === "ytPlayerData") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    if (tid >= 0 && msg.data) {
      ytPlayerByTab.set(tid, msg.data);
      saveSessionState();
      rebuildYouTubeTabMedia(tid);
    }
    sendResponse({ ok: true });
    return true;
  }
  if (msg.type === "sabrPostCaptured") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    if (tid >= 0 && msg.data && msg.data.url && msg.data.bodyB64) {
      const bytes = b64ToBytes(msg.data.bodyB64);
      if (bytes) {
        ingestSabrPost(tid, msg.data.url, bytes, msg.data.headers || null);
      }
    }
    sendResponse({ ok: true });
    return true;
  }
  if (msg.type === "pageStreamDetected") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    const isYtUrl = msg.item && msg.item.url && String(msg.item.url).includes("googlevideo.com");
    if (tid >= 0 && (!ytPlayerByTab.has(tid) || !isYtUrl)) {
      recordMediaForTab(tid, msg.item);
    }
    sendResponse({ ok: true });
    return true;
  }
  if (msg.type === "scanPageStreams") {
    const tid = typeof msg.tabId === "number" ? msg.tabId : sender && sender.tab ? sender.tab.id : -1;
    const targetUrl = msg.url || (sender && sender.tab ? sender.tab.url : "");
    ensureSessionLoaded().then(async () => {
      if (tid >= 0 && ytPlayerByTab.has(tid)) {
        await pCall(api.tabs, "sendMessage", tid, { type: "rescanYt" });
        await new Promise((r) => setTimeout(r, 150));
        rebuildYouTubeTabMedia(tid);
        sendResponse({ items: getPairedTabMedia(tid) });
        return;
      }
      if (tid >= 0 && targetUrl) {
        const items = await inspectPageStreamsInVelox(tid, targetUrl);
        sendResponse({ items });
      } else {
        sendResponse({ items: [] });
      }
    });
    return true;
  }
  if (msg.type === "sendToVelox") {
    const tid = sender && sender.tab ? sender.tab.id : -1;
    sendToVelox(msg.payload, tid).then((ok) => sendResponse({ ok }));
    return true;
  }
  if (msg.type === "grabPage") {
    grabPageToVelox(msg.url).then((ok) => sendResponse({ ok }));
    return true;
  }
  if (msg.type === "syncConfig") {
    syncRemoteConfig().then(() => sendResponse({ ok: true }));
    return true;
  }
  if (msg.type === "setIntercept") {
    api.tabs.query({ active: true, currentWindow: true }, (tabs) => {
      if (tabs && tabs[0]) updateBadgeForTab(tabs[0].id, !!msg.enabled);
    });
    sendResponse({ ok: true });
    return true;
  }
  if (msg.type === "closeMyTab") {
    if (sender && sender.tab && sender.tab.id >= 0) {
      pCall(api.tabs, "remove", sender.tab.id);
    }
    sendResponse({ ok: true });
    return true;
  }
  return false;
});

let relayWorkerActive = false;

async function executeRelayJob(apiBase, job) {
  let result = null;
  try {
    const candidateOrigin = (() => {
      const ref = job.tab_url || (job.headers && (job.headers.Referer || job.headers.referer)) || "";
      try {
        return ref ? new URL(ref).origin : "";
      } catch {
        return "";
      }
    })();

    const allTabs = (await pCall(api.tabs, "query", {})) || [];
    let targetTab = null;
    if (job.tab_url) {
      targetTab = allTabs.find((t) => t && t.url && t.url.split("#")[0] === job.tab_url.split("#")[0]);
    }
    if (!targetTab && candidateOrigin) {
      targetTab = allTabs.find((t) => t && t.url && t.url.startsWith(candidateOrigin));
    }
    if (!targetTab) {
      targetTab = allTabs.find((t) => t && t.active && t.url && /^https?:\/\//i.test(t.url));
    }

    if (targetTab && targetTab.id >= 0) {
      const tabResp = await pCall(api.tabs, "sendMessage", targetTab.id, {
        type: "relayFetch",
        url: job.url,
        headers: job.headers || {}
      });
      if (tabResp && tabResp.ok && tabResp.bodyB64) {
        result = {
          ok: true,
          status: tabResp.status || 200,
          content_type: tabResp.contentType || "",
          body_b64: tabResp.bodyB64
        };
      }
    }

    if (!result) {
      const resp = await fetch(job.url, { credentials: "include" });
      if (resp.ok) {
        const ab = await resp.arrayBuffer();
        if (ab.byteLength <= 32 * 1024 * 1024) {
          result = {
            ok: true,
            status: resp.status,
            content_type: resp.headers.get("content-type") || "",
            body_b64: bytesToB64(new Uint8Array(ab))
          };
        } else {
          result = { ok: false, status: resp.status, error: "relay payload too large" };
        }
      } else {
        result = {
          ok: false,
          status: resp.status,
          content_type: resp.headers.get("content-type") || "",
          error: `HTTP ${resp.status}`
        };
      }
    }
  } catch (err) {
    result = { ok: false, status: 0, error: String(err && err.message ? err.message : err) };
  }

  try {
    await fetch(`${apiBase}/relay/${encodeURIComponent(job.id)}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(result)
    });
  } catch {}
}

function kickRelayWorker() {
  if (relayWorkerActive) return;
  relayWorkerActive = true;
  (async () => {
    let backoffMs = 2000;
    try {
      while (relayWorkerActive) {
        const { apiBase } = await getConfig();
        try {
          const ctrl = new AbortController();
          const timer = setTimeout(() => ctrl.abort(), 22000);
          const res = await fetch(`${apiBase}/relay/next`, { signal: ctrl.signal });
          clearTimeout(timer);
          backoffMs = 2000;
          if (res.status === 200) {
            const data = await res.json().catch(() => null);
            if (data && data.id && data.url) {
              executeRelayJob(apiBase, data);
              continue;
            }
          }
          if (res.status !== 204 && !res.ok) {
            await new Promise((r) => setTimeout(r, backoffMs));
            backoffMs = Math.min(backoffMs * 2, 15000);
          }
        } catch {
          await new Promise((r) => setTimeout(r, backoffMs));
          backoffMs = Math.min(backoffMs * 2, 15000);
        }
      }
    } finally {
      relayWorkerActive = false;
    }
  })();
}
kickRelayWorker();
