(() => {
  if (window.__veloxPageHookInstalled) return;
  window.__veloxPageHookInstalled = true;

  const ORIGIN = window.origin || location.origin;
  const STREAM_RE = /\.(?:m3u8|mpd|f4m|ism\/manifest|mp4|webm|ogv|m4v|m4a|mp3|aac)(?:$|[?#])|\/videoplayback\?|\/video\/tos\/|^https?:\/\/[^/]+\/(?:playlist\/\w+\/\d+|hls\/\w+\/\w+)/i;
  const STREAM_CT_RE = /(?:mpegurl|dash\+xml|f4m|lumberjack\.manifest|video\/|audio\/)/i;
  const TEXT_INSPECT_RE = /(?:json|text|xml|mpegurl|dash|lumberjack|javascript)/i;
  const CONFIG_HINT_RE = /(?:player|config|playlist|manifest|watch|stream|video|media|item\/detail|m3u|mpd|hls|dash)/i;
  const EMBED_URL_RE = /https?:\/\/[^\s"'<>\\`]+?(?:\.(?:m3u8|mpd|mp4|webm|ogv|m4a)|\/videoplayback\?[^\s"'<>\\`]+)/gi;

  function classifyUrl(url, ct) {
    if (!url || typeof url !== "string" || !/^https?:\/\//i.test(url)) return null;
    const u = url.toLowerCase();
    const c = (ct || "").toLowerCase();
    if (u.includes("/videoplayback?") && (u.includes("sabr=1") || c.includes("vnd.yt-ump"))) {
      return null;
    }
    if (u.includes(".m3u8") || c.includes("mpegurl")) return "hls";
    if (u.includes(".mpd") || c.includes("dash+xml")) return "dash";
    if (STREAM_RE.test(u) || STREAM_CT_RE.test(c)) return "direct";
    return null;
  }

  function postItem(item) {
    if (!item || !item.url || !/^https?:\/\//i.test(item.url)) return;
    try {
      window.postMessage(
        {
          __veloxPageStream: true,
          url: item.url,
          audio_url: item.audio_url || null,
          kind: item.kind || "direct",
          ct: item.ct || "",
          clen: item.clen || 0,
          label: item.label || "",
          filename: item.filename || null,
          headers: item.headers || null
        },
        ORIGIN === "null" ? "*" : ORIGIN
      );
    } catch {
      // ignore sandboxed frame origin issues
    }
  }

  function emitStream(url, ct, headers) {
    const kind = classifyUrl(url, ct);
    if (!kind) return;
    postItem({ url, kind, ct: ct || "", headers: headers || null });
  }

  function normalizeInitHeaders(init) {
    const out = {};
    const raw = init && init.headers;
    if (!raw) return null;
    try {
      if (typeof Headers !== "undefined" && raw instanceof Headers) {
        raw.forEach((v, k) => {
          if (k && v) out[k] = String(v);
        });
      } else if (Array.isArray(raw)) {
        for (const pair of raw) {
          if (Array.isArray(pair) && pair[0] && pair[1]) out[String(pair[0])] = String(pair[1]);
        }
      } else if (typeof raw === "object") {
        for (const [k, v] of Object.entries(raw)) {
          if (k && v !== undefined && v !== null) out[k] = String(v);
        }
      }
    } catch {}
    return Object.keys(out).length ? out : null;
  }

  function mapYtFormat(f) {
    return {
      itag: Number(f.itag) || 0,
      lastModified: f.lastModified ? String(f.lastModified) : "0",
      xtags: f.xtags ? String(f.xtags) : null,
      mimeType: String(f.mimeType || ""),
      qualityLabel: f.qualityLabel ? String(f.qualityLabel) : "",
      width: Number(f.width) || 0,
      height: Number(f.height) || 0,
      fps: Number(f.fps) || 0,
      bitrate: Number(f.bitrate) || 0,
      contentLength: parseInt(f.contentLength || "0", 10) || 0,
      approxDurationMs: parseInt(f.approxDurationMs || "0", 10) || 0,
      url: typeof f.url === "string" && /^https?:\/\//i.test(f.url) ? f.url : null
    };
  }

  function inspectYouTubePlayerData(doc) {
    if (!doc || typeof doc !== "object" || !doc.streamingData) return;
    const sd = doc.streamingData;
    const videoId = (doc.videoDetails && doc.videoDetails.videoId) || "";
    const rawTitle = (doc.videoDetails && doc.videoDetails.title) || "";
    const safeTitle = rawTitle.replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_").trim().slice(0, 90);
    const adaptive = Array.isArray(sd.adaptiveFormats) ? sd.adaptiveFormats : [];
    const formats = Array.isArray(sd.formats) ? sd.formats : [];

    const sabrUrl =
      typeof sd.serverAbrStreamingUrl === "string" && /^https?:\/\//i.test(sd.serverAbrStreamingUrl)
        ? sd.serverAbrStreamingUrl
        : "";
    const ustreamerConfig =
      (doc.playerConfig &&
        doc.playerConfig.mediaCommonConfig &&
        doc.playerConfig.mediaCommonConfig.mediaUstreamerRequestConfig &&
        doc.playerConfig.mediaCommonConfig.mediaUstreamerRequestConfig.videoPlaybackUstreamerConfig) ||
      "";

    const cleanAdaptive = adaptive.filter((f) => f && f.itag && !f.drmFamilies).map(mapYtFormat);
    const cleanFormats = formats.filter((f) => f && f.itag && !f.drmFamilies).map(mapYtFormat);
    const hlsManifestUrl =
      typeof sd.hlsManifestUrl === "string" && /^https?:\/\//i.test(sd.hlsManifestUrl)
        ? sd.hlsManifestUrl
        : null;

    const rawCaps =
      (doc.captions &&
        doc.captions.playerCaptionsTracklistRenderer &&
        Array.isArray(doc.captions.playerCaptionsTracklistRenderer.captionTracks) &&
        doc.captions.playerCaptionsTracklistRenderer.captionTracks) ||
      [];
    const captions = [];
    const seenCapLang = new Set();
    for (const tr of rawCaps) {
      if (!tr || typeof tr.baseUrl !== "string" || !/^https?:\/\//i.test(tr.baseUrl)) continue;
      const lang = String(tr.languageCode || "und");
      if (seenCapLang.has(lang)) continue;
      seenCapLang.add(lang);
      const capName =
        (tr.name &&
          (tr.name.simpleText ||
            (Array.isArray(tr.name.runs) && tr.name.runs[0] && tr.name.runs[0].text))) ||
        lang;
      const vttUrl = tr.baseUrl.includes("fmt=")
        ? tr.baseUrl
        : `${tr.baseUrl}${tr.baseUrl.includes("?") ? "&" : "?"}fmt=vtt`;
      captions.push({ lang, name: String(capName), url: vttUrl });
      if (captions.length >= 4) break;
    }

    if (sabrUrl && ustreamerConfig && cleanAdaptive.length) {
      try {
        window.postMessage(
          {
            __veloxYtPlayer: true,
            videoId,
            title: rawTitle,
            safeTitle,
            sabrUrl,
            ustreamerConfig,
            adaptiveFormats: cleanAdaptive,
            formats: cleanFormats,
            hlsManifestUrl,
            captions
          },
          ORIGIN === "null" ? "*" : ORIGIN
        );
      } catch {
        // ignore sandboxed frame origin issues
      }
      return;
    }

    const audios = adaptive
      .filter((f) => f && f.url && !f.drmFamilies && String(f.mimeType || "").startsWith("audio/"))
      .sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0));
    const bestMp4Audio = audios.find((a) => String(a.mimeType || "").includes("mp4")) || audios[0] || null;

    const videos = adaptive
      .filter((f) => f && f.url && !f.drmFamilies && String(f.mimeType || "").startsWith("video/"))
      .sort((a, b) => (b.height || 0) - (a.height || 0) || (b.bitrate || 0) - (a.bitrate || 0));

    for (const v of videos.slice(0, 8)) {
      const isMp4 = String(v.mimeType || "").includes("mp4");
      const ext = isMp4 ? "mp4" : "webm";
      const clen = parseInt(v.contentLength || "0", 10) || 0;
      const q = v.qualityLabel || (v.height ? `${v.height}p` : "Video");
      const sizeStr = clen > 1048576 ? ` · ${(clen / 1048576).toFixed(1)} MB` : "";
      postItem({
        url: v.url,
        audio_url: bestMp4Audio ? bestMp4Audio.url : null,
        kind: "direct",
        ct: (v.mimeType || "").split(";")[0],
        clen,
        label: `${q} ${ext.toUpperCase()}${bestMp4Audio ? " + Audio" : ""}${sizeStr}`,
        filename: safeTitle ? `${safeTitle}.${ext}` : null
      });
    }
    for (const m of formats.slice(0, 3)) {
      if (!m || !m.url || m.drmFamilies) continue;
      postItem({
        url: m.url,
        kind: "direct",
        ct: (m.mimeType || "").split(";")[0],
        clen: parseInt(m.contentLength || "0", 10) || 0,
        label: `${m.qualityLabel || "360p"} MP4 (Muxed)`,
        filename: safeTitle ? `${safeTitle}.mp4` : null
      });
    }
    if (hlsManifestUrl) {
      postItem({
        url: hlsManifestUrl,
        kind: "hls",
        ct: "application/vnd.apple.mpegurl",
        label: "HLS Stream (.m3u8)",
        filename: safeTitle ? `${safeTitle}.mp4` : null
      });
    }
    for (const cap of captions) {
      postItem({
        url: cap.url,
        kind: "direct",
        ct: "text/vtt",
        label: `Subtitles — ${cap.name} (.vtt)`,
        filename: safeTitle ? `${safeTitle}.${cap.lang}.vtt` : null
      });
    }
  }

  function inspectTikTokUniversalDom() {
    try {
      const el = document.getElementById("__UNIVERSAL_DATA_FOR_REHYDRATION__") || document.getElementById("SIGI_STATE");
      if (!el || !el.textContent) return;
      const data = JSON.parse(el.textContent);
      const scope = data.__DEFAULT_SCOPE__ || {};
      const detail = scope["webapp.video-detail"] || scope["webapp.reflow.video.detail"] || null;
      let item = detail && detail.itemInfo && detail.itemInfo.itemStruct;
      if (!item && data.ItemModule) {
        const vals = Object.values(data.ItemModule);
        item = vals[0];
      }
      if (!item || !item.video) return;
      const vid = item.video;
      const author = (item.author && item.author.uniqueId) || "";
      const desc = (item.desc || "").trim();
      const rawTitle = author && desc ? `${author} - ${desc}` : desc || author || "tiktok_video";
      const safeTitle = rawTitle.replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_").trim().slice(0, 90);

      const bis = Array.isArray(vid.bitrateInfo) ? [...vid.bitrateInfo] : [];
      bis.sort((a, b) => (b.Bitrate || 0) - (a.Bitrate || 0));
      for (const bi of bis.slice(0, 4)) {
        const pa = bi && bi.PlayAddr;
        const urls = pa && Array.isArray(pa.UrlList) ? pa.UrlList.filter((u) => /^https?:\/\//i.test(u)) : [];
        if (!urls.length) continue;
        const size = parseInt(pa.DataSize || "0", 10) || 0;
        const res = pa.Width && pa.Height ? `${pa.Width}x${pa.Height}` : bi.GearName || "MP4";
        const sizeStr = size > 1048576 ? ` · ${(size / 1048576).toFixed(1)} MB` : "";
        postItem({
          url: urls[0],
          kind: "direct",
          ct: "video/mp4",
          clen: size,
          label: `TikTok ${res} ${(bi.CodecType || "MP4").toUpperCase()}${sizeStr}`,
          filename: `${safeTitle}.mp4`
        });
      }
      if (typeof vid.playAddr === "string" && /^https?:\/\//i.test(vid.playAddr)) {
        postItem({
          url: vid.playAddr,
          kind: "direct",
          ct: "video/mp4",
          label: "TikTok MP4 (PlayAddr)",
          filename: `${safeTitle}.mp4`
        });
      }
    } catch {
      // ignore malformed or absent SSR JSON
    }
  }

  function inspectJsonLdVideos() {
    try {
      for (const s of document.querySelectorAll('script[type="application/ld+json"]')) {
        if (!s.textContent || s.textContent.length > 262144) continue;
        const data = JSON.parse(s.textContent);
        const walk = (node) => {
          if (!node || typeof node !== "object") return;
          if (Array.isArray(node)) {
            node.forEach(walk);
            return;
          }
          if (typeof node.contentUrl === "string" && /^https?:\/\//i.test(node.contentUrl)) {
            const k = classifyUrl(node.contentUrl, "") || "direct";
            postItem({ url: node.contentUrl, kind: k, label: node.name ? String(node.name).slice(0, 48) : "Page Video" });
          }
          if (node.video) walk(node.video);
          if (node["@graph"]) walk(node["@graph"]);
        };
        walk(data);
      }
    } catch {}
  }

  const sniffedResponses = typeof WeakSet === "function" ? new WeakSet() : null;

  function pickSiteTitle(node, fallback) {
    if (node && typeof node === "object") {
      for (const k of ["title", "name", "caption", "text", "full_text"]) {
        if (typeof node[k] === "string" && node[k].trim()) {
          return node[k].replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_").trim().slice(0, 80);
        }
      }
    }
    return fallback || "";
  }

  function inspectStructuredResponseJson(respUrl, text, reqHeaders) {
    const trimmed = text.trimStart();
    if (!trimmed.startsWith("{") && !trimmed.startsWith("[")) return false;
    if (
      !/"(?:playable_url|browser_native_|video_versions|video_info|progressive|durl|hlsManifestUrl|flashvars|transcodings|progressive_url|media_url)"/.test(
        trimmed
      )
    ) {
      return false;
    }
    let root;
    try {
      root = JSON.parse(trimmed);
    } catch {
      return false;
    }
    const visited = typeof WeakSet === "function" ? new WeakSet() : null;
    const budget = { count: 420 };
    let emitted = 0;

    function walk(node, titleHint) {
      if (!node || typeof node !== "object" || budget.count <= 0) return;
      if (visited) {
        if (visited.has(node)) return;
        visited.add(node);
      }
      budget.count--;
      if (Array.isArray(node)) {
        for (let i = 0; i < node.length && i < 24 && budget.count > 0; i++) {
          walk(node[i], titleHint);
        }
        return;
      }
      const nextTitle = pickSiteTitle(node, titleHint);

      // Facebook Relay / GraphQL video objects
      const fbPairs = [
        ["playable_url_quality_hd", "1080p HD MP4 (Facebook)"],
        ["browser_native_hd_url", "720p HD MP4 (Facebook)"],
        ["playable_url", "SD MP4 (Facebook)"],
        ["browser_native_sd_url", "SD MP4 (Facebook)"]
      ];
      for (const [k, lbl] of fbPairs) {
        if (typeof node[k] === "string" && /^https?:\/\//i.test(node[k])) {
          postItem({
            url: node[k],
            kind: "direct",
            ct: "video/mp4",
            label: lbl,
            filename: nextTitle ? `${nextTitle}.mp4` : null,
            headers: reqHeaders || null
          });
          emitted++;
        }
      }

      // Instagram `video_versions` array
      if (Array.isArray(node.video_versions) && node.video_versions.length) {
        const sortedIg = node.video_versions
          .filter((v) => v && typeof v.url === "string" && /^https?:\/\//i.test(v.url))
          .slice()
          .sort((a, b) => (b.width || 0) * (b.height || 0) - (a.width || 0) * (a.height || 0));
        for (const v of sortedIg.slice(0, 3)) {
          const res = v.width && v.height ? `${v.width}x${v.height} ` : "";
          postItem({
            url: v.url,
            kind: "direct",
            ct: "video/mp4",
            label: `${res}MP4 (Instagram)`.trim(),
            filename: nextTitle ? `${nextTitle}.mp4` : null,
            headers: reqHeaders || null
          });
          emitted++;
        }
      }

      // X / Twitter `video_info.variants`
      if (node.video_info && Array.isArray(node.video_info.variants)) {
        const mp4Vars = node.video_info.variants
          .filter((v) => v && typeof v.url === "string" && /^https?:\/\//i.test(v.url) && /mp4/i.test(v.content_type || ""))
          .slice()
          .sort((a, b) => (b.bitrate || 0) - (a.bitrate || 0));
        for (const v of mp4Vars.slice(0, 4)) {
          const kbps = v.bitrate ? ` (${Math.round(v.bitrate / 1000)} kbps)` : "";
          postItem({
            url: v.url,
            kind: "direct",
            ct: "video/mp4",
            label: `MP4${kbps} (X/Twitter)`,
            filename: nextTitle ? `${nextTitle}.mp4` : null,
            headers: reqHeaders || null
          });
          emitted++;
        }
        const hlsVar = node.video_info.variants.find(
          (v) => v && typeof v.url === "string" && /^https?:\/\//i.test(v.url) && /mpegurl/i.test(v.content_type || "")
        );
        if (hlsVar) {
          postItem({
            url: hlsVar.url,
            kind: "hls",
            ct: "application/vnd.apple.mpegurl",
            label: "HLS Stream (.m3u8 · X/Twitter)",
            filename: nextTitle ? `${nextTitle}.mp4` : null,
            headers: reqHeaders || null
          });
          emitted++;
        }
      }

      // Vimeo player config `request.files`
      if (node.request && node.request.files && typeof node.request.files === "object") {
        const pf = node.request.files;
        if (Array.isArray(pf.progressive)) {
          const sortedVm = pf.progressive
            .filter((v) => v && typeof v.url === "string" && /^https?:\/\//i.test(v.url))
            .slice()
            .sort((a, b) => (b.height || 0) - (a.height || 0));
          for (const v of sortedVm.slice(0, 5)) {
            postItem({
              url: v.url,
              kind: "direct",
              ct: "video/mp4",
              label: `${v.quality || (v.height ? `${v.height}p` : "Video")} MP4 (Vimeo)`,
              filename: nextTitle ? `${nextTitle}.mp4` : null,
              headers: reqHeaders || null
            });
            emitted++;
          }
        }
        if (pf.hls && pf.hls.cdns && typeof pf.hls.cdns === "object") {
          for (const cdn of Object.values(pf.hls.cdns)) {
            if (cdn && typeof cdn.url === "string" && /^https?:\/\//i.test(cdn.url)) {
              postItem({
                url: cdn.url,
                kind: "hls",
                ct: "application/vnd.apple.mpegurl",
                label: "HLS Stream (.m3u8 · Vimeo)",
                filename: nextTitle ? `${nextTitle}.mp4` : null,
                headers: reqHeaders || null
              });
              emitted++;
              break;
            }
          }
        }
      }

      // Bilibili playurl (`dash` / `durl`)
      if (node.dash && Array.isArray(node.dash.video) && node.dash.video.length) {
        const aud = Array.isArray(node.dash.audio) && node.dash.audio[0];
        const audUrl = aud && (aud.baseUrl || aud.base_url);
        for (const v of node.dash.video.slice(0, 4)) {
          const vUrl = v && (v.baseUrl || v.base_url);
          if (typeof vUrl === "string" && /^https?:\/\//i.test(vUrl)) {
            postItem({
              url: vUrl,
              audio_url: typeof audUrl === "string" && /^https?:\/\//i.test(audUrl) ? audUrl : null,
              kind: "direct",
              ct: "video/mp4",
              label: `${v.height ? `${v.height}p ` : ""}MP4${audUrl ? " + Audio" : ""} (Bilibili)`.trim(),
              filename: nextTitle ? `${nextTitle}.mp4` : null,
              headers: reqHeaders || { Referer: location.href }
            });
            emitted++;
          }
        }
      } else if (Array.isArray(node.durl)) {
        for (const d of node.durl.slice(0, 2)) {
          if (d && typeof d.url === "string" && /^https?:\/\//i.test(d.url)) {
            postItem({
              url: d.url,
              kind: "direct",
              ct: "video/mp4",
              clen: d.size || 0,
              label: "MP4 Video (Bilibili)",
              filename: nextTitle ? `${nextTitle}.mp4` : null,
              headers: reqHeaders || { Referer: location.href }
            });
            emitted++;
          }
        }
      }

      // OK.ru metadata / videos
      if (node.flashvars && typeof node.flashvars.metadata === "string") {
        try {
          walk(JSON.parse(node.flashvars.metadata), nextTitle);
        } catch {}
      }
      if (Array.isArray(node.videos) && node.videos.some((x) => x && x.name && x.url)) {
        for (const v of node.videos.slice(0, 6)) {
          if (v && typeof v.url === "string" && /^https?:\/\//i.test(v.url)) {
            postItem({
              url: v.url,
              kind: "direct",
              ct: "video/mp4",
              label: `${String(v.name || "MP4").toUpperCase()} MP4 (OK.ru)`,
              filename: nextTitle ? `${nextTitle}.mp4` : null,
              headers: reqHeaders || { Referer: location.href }
            });
            emitted++;
          }
        }
      }
      // SoundCloud resolved media transcodings / CDN playlists
      if (node.media && Array.isArray(node.media.transcodings)) {
        for (const tr of node.media.transcodings.slice(0, 6)) {
          const u = tr && tr.url;
          if (typeof u === "string" && /^https?:\/\//i.test(u) && /sndcdn\.com|\.m3u8/i.test(u)) {
            const proto = (tr.format && tr.format.protocol) || "";
            const mime = (tr.format && tr.format.mime_type) || "audio/mpeg";
            const ext = mime.includes("opus") ? "opus" : mime.includes("mpeg") ? "mp3" : "m4a";
            postItem({
              url: u,
              kind: proto === "progressive" ? "direct" : "hls",
              ct: mime,
              label: `${ext.toUpperCase()} (${proto === "progressive" ? "Progressive" : "HLS"} · SoundCloud)`,
              filename: nextTitle ? `${nextTitle}.${ext}` : null,
              headers: reqHeaders || null
            });
            emitted++;
          }
        }
      }
      if (typeof node.hlsManifestUrl === "string" && /^https?:\/\//i.test(node.hlsManifestUrl)) {
        postItem({
          url: node.hlsManifestUrl,
          kind: "hls",
          ct: "application/vnd.apple.mpegurl",
          label: "HLS Stream (.m3u8)",
          filename: nextTitle ? `${nextTitle}.mp4` : null,
          headers: reqHeaders || null
        });
        emitted++;
      }

      const keys = Object.keys(node);
      for (let i = 0; i < keys.length && i < 40 && budget.count > 0; i++) {
        const val = node[keys[i]];
        if (val && typeof val === "object") {
          walk(val, nextTitle);
        }
      }
    }

    walk(root, "");
    return emitted > 0;
  }

  function inspectResponseBody(respUrl, text, reqHeaders) {
    if (!text || text.length > 768000) return;
    const head = text.slice(0, 240).trimStart();

    // Universal IDM-style manifest body sniffing (works even on extensionless URLs!).
    if (head.startsWith("#EXTM3U") && respUrl && /^https?:\/\//i.test(respUrl)) {
      postItem({ url: respUrl, kind: "hls", ct: "application/vnd.apple.mpegurl", label: "HLS Stream (.m3u8)", headers: reqHeaders || null });
      return;
    }
    if ((head.startsWith("<MPD") || (head.startsWith("<?xml") && head.includes("<MPD"))) && respUrl && /^https?:\/\//i.test(respUrl)) {
      postItem({ url: respUrl, kind: "dash", ct: "application/dash+xml", label: "DASH Stream (.mpd)", headers: reqHeaders || null });
      return;
    }
    if (text.includes('"streamingData"') && text.includes('"videoDetails"')) {
      try {
        inspectYouTubePlayerData(JSON.parse(text));
        return;
      } catch {}
    }
    inspectStructuredResponseJson(respUrl, text, reqHeaders);
    const normalized = text.replace(/\\\//g, "/").replace(/\\u0026/gi, "&").replace(/\\u002F/gi, "/");
    let m;
    EMBED_URL_RE.lastIndex = 0;
    let count = 0;
    while ((m = EMBED_URL_RE.exec(normalized)) !== null && count < 12) {
      count++;
      emitStream(m[0], "");
    }
  }

  function bytesToBase64(bytes) {
    if (!bytes || !bytes.length || bytes.length > 262144) return "";
    let bin = "";
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      bin += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return btoa(bin);
  }

  let latestNonAdSabr = null;
  let latestTokenSabr = null;

  function emitSabrPost(url, bytes, reqHdrs) {
    if (!url || !bytes || !bytes.length || bytes.length > 262144) return;
    const bodyB64 = bytesToBase64(bytes);
    if (!bodyB64) return;
    const isAd = /[?&]ctier=L(?:&|$)/i.test(url);
    const snap = { url, bodyB64, headers: reqHdrs || null, ts: Date.now() };
    if (isAd) {
      latestTokenSabr = snap;
    } else {
      latestNonAdSabr = snap;
    }
    try {
      window.postMessage(
        { __veloxSabrPost: true, url, bodyB64, headers: reqHdrs || null },
        ORIGIN === "null" ? "*" : ORIGIN
      );
    } catch {}
  }

  function extractAndEmitSabrBody(url, rawBody, reqHdrs) {
    if (!url || !rawBody || !url.includes("sabr=1")) return;
    try {
      if (rawBody instanceof Uint8Array) {
        emitSabrPost(url, rawBody, reqHdrs);
      } else if (ArrayBuffer.isView(rawBody)) {
        emitSabrPost(url, new Uint8Array(rawBody.buffer, rawBody.byteOffset, rawBody.byteLength), reqHdrs);
      } else if (rawBody instanceof ArrayBuffer) {
        emitSabrPost(url, new Uint8Array(rawBody), reqHdrs);
      } else if (typeof Blob !== "undefined" && rawBody instanceof Blob && rawBody.size > 0 && rawBody.size <= 262144) {
        rawBody.arrayBuffer().then((ab) => emitSabrPost(url, new Uint8Array(ab), reqHdrs)).catch(() => {});
      } else if (typeof Request !== "undefined" && rawBody instanceof Request && rawBody.body) {
        rawBody.clone().arrayBuffer().then((ab) => emitSabrPost(url, new Uint8Array(ab), reqHdrs)).catch(() => {});
      }
    } catch {}
  }

  function replayCachedSabrPosts() {
    for (const snap of [latestTokenSabr, latestNonAdSabr]) {
      if (!snap || !snap.url || !snap.bodyB64) continue;
      try {
        window.postMessage(
          { __veloxSabrPost: true, url: snap.url, bodyB64: snap.bodyB64, headers: snap.headers || null },
          ORIGIN === "null" ? "*" : ORIGIN
        );
      } catch {}
    }
  }

  function inspectResponseBuffer(respUrl, buf, reqHeaders) {
    if (!buf || !buf.byteLength || buf.byteLength > 768000) return;
    try {
      const txt = new TextDecoder("utf-8", { fatal: false }).decode(new Uint8Array(buf));
      inspectResponseBody(respUrl, txt, reqHeaders);
    } catch {}
  }

  if (typeof window.fetch === "function") {
    const origFetch = window.fetch;
    window.fetch = function (...args) {
      let reqUrl = "";
      let reqMethod = "GET";
      let reqHdrs = null;
      try {
        const arg0 = args[0];
        const arg1 = args[1];
        reqUrl = typeof arg0 === "string" ? arg0 : arg0 && arg0.url ? String(arg0.url) : "";
        reqMethod = String((arg1 && arg1.method) || (arg0 && arg0.method) || "GET").toUpperCase();
        reqHdrs = normalizeInitHeaders(arg1) || (arg0 && arg0.headers ? normalizeInitHeaders(arg0) : null);
        if (reqMethod === "POST" && reqUrl.includes("sabr=1")) {
          if (arg1 && arg1.body) {
            extractAndEmitSabrBody(reqUrl, arg1.body, reqHdrs);
          } else if (typeof Request !== "undefined" && arg0 instanceof Request) {
            extractAndEmitSabrBody(reqUrl, arg0, reqHdrs);
          }
        }
        if (reqUrl) emitStream(reqUrl, "", reqHdrs);
      } catch {}
      const p = origFetch.apply(this, args);
      try {
        p.then((res) => {
          if (!res || !res.url) return;
          const ct = res.headers && typeof res.headers.get === "function" ? res.headers.get("content-type") || "" : "";
          const lowCt = ct.toLowerCase();
          emitStream(res.url, ct, reqHdrs);
          const shouldSniff =
            res.ok &&
            res.type !== "opaque" &&
            !lowCt.startsWith("video/") &&
            !lowCt.startsWith("audio/") &&
            !lowCt.startsWith("image/") &&
            (TEXT_INSPECT_RE.test(ct) ||
              CONFIG_HINT_RE.test(res.url) ||
              lowCt === "" ||
              lowCt.includes("octet-stream"));
          if (shouldSniff) {
            if (sniffedResponses) sniffedResponses.add(res);
            const cloned = res.clone();
            if (sniffedResponses) sniffedResponses.add(cloned);
            cloned.arrayBuffer().then((ab) => inspectResponseBuffer(res.url, ab, reqHdrs)).catch(() => {});
          }
        }).catch(() => {});
      } catch {
        // never interfere with page fetch
      }
      return p;
    };
  }

  // Hook Response.prototype.{text,json,arrayBuffer,blob,clone,body} (IDM document.js parity).
  if (typeof Response !== "undefined" && Response.prototype) {
    const teedBodies = typeof WeakMap === "function" ? new WeakMap() : null;
    const canInspectResp = (res) => {
      if (!res || (sniffedResponses && sniffedResponses.has(res))) return null;
      const rUrl = res.url ? String(res.url) : "";
      if (!rUrl || !/^https?:\/\//i.test(rUrl)) return null;
      const ct = res.headers && typeof res.headers.get === "function" ? res.headers.get("content-type") || "" : "";
      const lowCt = ct.toLowerCase();
      if (lowCt.startsWith("video/") || lowCt.startsWith("audio/") || lowCt.startsWith("image/")) return null;
      if (!(TEXT_INSPECT_RE.test(ct) || CONFIG_HINT_RE.test(rUrl) || lowCt === "" || lowCt.includes("octet-stream"))) {
        return null;
      }
      return rUrl;
    };

    const wrapBodyMethod = (methodName, mode) => {
      const origFn = Response.prototype[methodName];
      if (typeof origFn !== "function") return;
      Response.prototype[methodName] = function () {
        const self = this;
        const rUrl = canInspectResp(self);
        if (rUrl && sniffedResponses) sniffedResponses.add(self);
        const p = origFn.apply(self, arguments);
        if (rUrl) {
          try {
            p.then((val) => {
              try {
                if (mode === "text" && typeof val === "string" && val.length > 0 && val.length <= 768000) {
                  inspectResponseBody(rUrl, val, null);
                } else if (mode === "json" && val && typeof val === "object") {
                  const s = JSON.stringify(val);
                  if (s && s.length > 0 && s.length <= 768000) {
                    inspectResponseBody(rUrl, s, null);
                  }
                } else if (mode === "ab" && val && val.byteLength > 0 && val.byteLength <= 768000) {
                  inspectResponseBuffer(rUrl, val, null);
                } else if (mode === "blob" && val && typeof val.arrayBuffer === "function" && val.size > 0 && val.size <= 768000) {
                  val.arrayBuffer().then((ab) => inspectResponseBuffer(rUrl, ab, null)).catch(() => {});
                }
              } catch {}
            }).catch(() => {});
          } catch {}
        }
        return p;
      };
    };

    wrapBodyMethod("text", "text");
    wrapBodyMethod("json", "json");
    wrapBodyMethod("arrayBuffer", "ab");
    wrapBodyMethod("blob", "blob");

    const origClone = Response.prototype.clone;
    if (typeof origClone === "function") {
      Response.prototype.clone = function () {
        const cloned = origClone.apply(this, arguments);
        try {
          if (sniffedResponses && sniffedResponses.has(this) && cloned) {
            sniffedResponses.add(cloned);
          }
        } catch {}
        return cloned;
      };
    }

    const bodyDesc = Object.getOwnPropertyDescriptor(Response.prototype, "body");
    if (bodyDesc && typeof bodyDesc.get === "function") {
      Object.defineProperty(Response.prototype, "body", {
        configurable: true,
        enumerable: bodyDesc.enumerable,
        get: function () {
          if (teedBodies && teedBodies.has(this)) {
            return teedBodies.get(this);
          }
          const origStream = bodyDesc.get.call(this);
          if (!origStream || typeof origStream.tee !== "function") {
            return origStream;
          }
          const rUrl = canInspectResp(this);
          if (!rUrl) {
            return origStream;
          }
          try {
            if (sniffedResponses) sniffedResponses.add(this);
            const [passStream, inspectStream] = origStream.tee();
            if (teedBodies) teedBodies.set(this, passStream);
            const reader = inspectStream.getReader();
            const decoder = new TextDecoder("utf-8", { fatal: false });
            let acc = "";
            const pump = () =>
              reader
                .read()
                .then(({ done, value }) => {
                  if (done) {
                    acc += decoder.decode();
                    if (acc.length > 0 && acc.length <= 768000) {
                      inspectResponseBody(rUrl, acc, null);
                    }
                    return;
                  }
                  if (value) {
                    acc += decoder.decode(value, { stream: true });
                    if (acc.length > 524288) {
                      try {
                        reader.cancel().catch(() => {});
                      } catch {}
                      if (acc.length <= 768000) inspectResponseBody(rUrl, acc, null);
                      return;
                    }
                  }
                  return pump();
                })
                .catch(() => {});
            pump();
            return passStream;
          } catch {
            return origStream;
          }
        }
      });
    }
  }

  if (typeof XMLHttpRequest !== "undefined") {
    const origOpen = XMLHttpRequest.prototype.open;
    const origSetHeader = XMLHttpRequest.prototype.setRequestHeader;
    const origSend = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
      try {
        this.__veloxMethod = String(method || "GET").toUpperCase();
        this.__veloxUrl = typeof url === "string" ? new URL(url, location.href).href : "";
        this.__veloxHdrs = {};
      } catch {
        this.__veloxMethod = "GET";
        this.__veloxUrl = "";
        this.__veloxHdrs = {};
      }
      return origOpen.apply(this, arguments);
    };
    XMLHttpRequest.prototype.setRequestHeader = function (name, value) {
      try {
        if (this.__veloxHdrs && name && value !== undefined && value !== null) {
          this.__veloxHdrs[String(name)] = String(value);
        }
      } catch {}
      return origSetHeader.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function (body) {
      try {
        const reqHdrs = this.__veloxHdrs && Object.keys(this.__veloxHdrs).length ? this.__veloxHdrs : null;
        if (this.__veloxMethod === "POST" && this.__veloxUrl && this.__veloxUrl.includes("sabr=1")) {
          extractAndEmitSabrBody(this.__veloxUrl, body, reqHdrs);
        }
        this.addEventListener("loadend", function () {
          try {
            const finalUrl = this.responseURL || this.__veloxUrl;
            const ct = this.getResponseHeader ? this.getResponseHeader("content-type") || "" : "";
            const lowCt = ct.toLowerCase();
            const hdrs = this.__veloxHdrs && Object.keys(this.__veloxHdrs).length ? this.__veloxHdrs : null;
            emitStream(finalUrl, ct, hdrs);
            const canSniff =
              !lowCt.startsWith("video/") &&
              !lowCt.startsWith("audio/") &&
              !lowCt.startsWith("image/") &&
              (TEXT_INSPECT_RE.test(ct) ||
                CONFIG_HINT_RE.test(finalUrl) ||
                lowCt === "" ||
                lowCt.includes("octet-stream"));
            if (!canSniff) return;
            if ((this.responseType === "" || this.responseType === "text") && typeof this.responseText === "string") {
              inspectResponseBody(finalUrl, this.responseText, hdrs);
            } else if (this.responseType === "arraybuffer" && this.response instanceof ArrayBuffer) {
              inspectResponseBuffer(finalUrl, this.response, hdrs);
            }
          } catch {
            // ignore
          }
        });
      } catch {
        // ignore
      }
      return origSend.apply(this, arguments);
    };
  }

  // Walk React Fiber nodes upward from Facebook <video> elements + OK.ru OKVideo DOM metadata.
  function inspectSiteDomMetadata() {
    const host = (location.hostname || "").toLowerCase();
    try {
      if (host.includes("facebook.com") || host.includes("messenger.com")) {
        for (const vid of document.querySelectorAll("video")) {
          const fiberKey = Object.keys(vid).find(
            (k) => k.startsWith("__reactFiber$") || k.startsWith("__reactInternalInstance$") || k.startsWith("__reactProps$")
          );
          if (!fiberKey) continue;
          let node = vid[fiberKey];
          for (let depth = 0; node && depth < 14; depth++) {
            const props = node.memoizedProps || node.pendingProps || node;
            if (props && typeof props === "object") {
              try {
                const candidate = props.coreVideoPlayerMetaData || props.videoData || props;
                const s = JSON.stringify(candidate);
                if (s && s.length < 65536) {
                  inspectStructuredResponseJson(location.href, s, null);
                }
              } catch {}
            }
            node = node.return;
          }
        }
      }
      if (host.includes("ok.ru") || host.includes("odnoklassniki.ru")) {
        for (const el of document.querySelectorAll('[data-module="OKVideo"][data-options]')) {
          const raw = el.getAttribute("data-options");
          if (raw && raw.length < 131072) {
            inspectStructuredResponseJson(location.href, raw, null);
          }
        }
      }
    } catch {}
  }

  function scanInitialPageGlobals() {
    replayCachedSabrPosts();
    try {
      const mp = document.getElementById("movie_player");
      if (mp && typeof mp.getPlayerResponse === "function") {
        const liveResp = mp.getPlayerResponse();
        if (liveResp && liveResp.streamingData) {
          inspectYouTubePlayerData(liveResp);
        }
      } else if (window.ytInitialPlayerResponse) {
        inspectYouTubePlayerData(window.ytInitialPlayerResponse);
      }
      if (window.__playinfo__ && typeof window.__playinfo__ === "object") {
        inspectStructuredResponseJson(location.href, JSON.stringify(window.__playinfo__), {
          Referer: location.href
        });
      }
      if (Array.isArray(window.__sc_hydration)) {
        inspectStructuredResponseJson(location.href, JSON.stringify(window.__sc_hydration), null);
      }
    } catch {}
    if ((location.hostname || "").toLowerCase().includes("tiktok.com")) {
      inspectTikTokUniversalDom();
    }
    try {
      for (const el of document.querySelectorAll("video, audio, video source, audio source")) {
        const tag = (el.tagName || "").toUpperCase();
        const isAudio = tag === "AUDIO" || (el.parentElement && el.parentElement.tagName === "AUDIO");
        const srcUrl = el.currentSrc || el.src || el.getAttribute("src") || "";
        if (
          srcUrl &&
          /^https?:\/\//i.test(srcUrl) &&
          !/(?:doubleclick\.net|googlesyndication\.com|adsystem)/i.test(srcUrl)
        ) {
          emitStream(srcUrl, isAudio ? "audio/mpeg" : "video/mp4", null);
        }
      }
    } catch {}
    inspectSiteDomMetadata();
    inspectJsonLdVideos();
  }

  try {
    const srcDesc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, "src");
    if (srcDesc && typeof srcDesc.set === "function" && typeof srcDesc.get === "function") {
      Object.defineProperty(HTMLMediaElement.prototype, "src", {
        configurable: true,
        enumerable: srcDesc.enumerable,
        get() {
          return srcDesc.get.call(this);
        },
        set(val) {
          try {
            if (
              typeof val === "string" &&
              /^https?:\/\//i.test(val) &&
              !/(?:doubleclick\.net|googlesyndication\.com|adsystem)/i.test(val)
            ) {
              emitStream(val, this.tagName === "AUDIO" ? "audio/mpeg" : "video/mp4", null);
            }
          } catch {}
          return srcDesc.set.call(this, val);
        }
      });
    }
  } catch {}

  window.addEventListener("message", (ev) => {
    if (ev && ev.data && ev.data.__veloxRescanYt) {
      scanInitialPageGlobals();
    }
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => setTimeout(scanInitialPageGlobals, 350), { once: true });
  } else {
    setTimeout(scanInitialPageGlobals, 250);
  }
  document.addEventListener("yt-navigate-finish", () => {
    setTimeout(scanInitialPageGlobals, 350);
    setTimeout(scanInitialPageGlobals, 1200);
  });
})();
