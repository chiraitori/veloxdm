(() => {
  if (window.__veloxInjected) return;
  window.__veloxInjected = true;

  const api = typeof browser !== "undefined" ? browser : chrome;
  const IS_TOP = window.self === window.top;
  const ORIGIN = window.origin || location.origin;

  let detectedStreams = [];
  let dismissedForUrl = null;
  let panelOpen = false;
  let lastUrl = location.href;
  let lastPointer = { x: -1, y: -1 };
  let activeVideo = null;
  let rafPending = false;

  let hostEl = null;
  let shadowRoot = null;
  let anchorEl = null;
  let barEl = null;
  let badgeEl = null;
  let dropdownEl = null;

  let videoResizeObserver = null;
  let videoIntersectObserver = null;
  const observedVideos = new WeakSet();
  const visibleMap = new WeakMap();

  function injectPageHook() {
    try {
      const root = document.head || document.documentElement;
      if (!root) return;
      const s = document.createElement("script");
      s.src = api.runtime.getURL("page_hook.js");
      s.onload = () => s.remove();
      s.onerror = () => s.remove();
      root.appendChild(s);
    } catch {
      // ignore strict CSP frames
    }
  }
  injectPageHook();

  window.addEventListener("message", (ev) => {
    if (!ev || !ev.data) return;
    if (ORIGIN !== "null" && ev.origin && ev.origin !== ORIGIN) return;
    if (ev.data.__veloxSabrPost) {
      api.runtime.sendMessage(
        {
          type: "sabrPostCaptured",
          data: {
            url: ev.data.url || "",
            bodyB64: ev.data.bodyB64 || "",
            headers: ev.data.headers || null
          }
        },
        () => {
          void api.runtime.lastError;
        }
      );
      return;
    }
    if (ev.data.__veloxYtPlayer) {
      api.runtime.sendMessage(
        {
          type: "ytPlayerData",
          data: {
            videoId: ev.data.videoId || "",
            title: ev.data.title || "",
            safeTitle: ev.data.safeTitle || "",
            sabrUrl: ev.data.sabrUrl || "",
            ustreamerConfig: ev.data.ustreamerConfig || "",
            adaptiveFormats: Array.isArray(ev.data.adaptiveFormats) ? ev.data.adaptiveFormats : [],
            formats: Array.isArray(ev.data.formats) ? ev.data.formats : [],
            hlsManifestUrl: ev.data.hlsManifestUrl || null,
            captions: Array.isArray(ev.data.captions) ? ev.data.captions : []
          }
        },
        () => {
          void api.runtime.lastError;
        }
      );
      return;
    }
    if (!ev.data.__veloxPageStream) return;
    api.runtime.sendMessage(
      {
        type: "pageStreamDetected",
        item: {
          url: ev.data.url,
          audio_url: ev.data.audio_url || null,
          kind: ev.data.kind || "direct",
          ct: ev.data.ct || "",
          clen: ev.data.clen || 0,
          label: ev.data.label || "",
          filename: ev.data.filename || null,
          headers: ev.data.headers || null
        }
      },
      () => {
        void api.runtime.lastError;
      }
    );
  });

  function sanitizeFilenameStem(raw) {
    if (!raw) return "";
    return String(raw)
      .replace(/^\(\d+\)\s*/, "")
      .replace(/\s*[-–|·]\s*(?:YouTube|TikTok|Vimeo|Instagram|Facebook)\s*$/i, "")
      .replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_")
      .replace(/\s+/g, " ")
      .trim()
      .replace(/^\.+|\.+$/g, "")
      .slice(0, 96);
  }

  function extractCleanPageTitle() {
    const host = (location.hostname || "").toLowerCase();
    let raw = "";
    if (host.includes("youtube.com")) {
      const h1 =
        document.querySelector("ytd-watch-metadata h1 yt-formatted-string") ||
        document.querySelector("h1.ytd-watch-metadata") ||
        document.querySelector("#title h1");
      if (h1 && h1.textContent && h1.textContent.trim()) raw = h1.textContent.trim();
    } else if (host.includes("tiktok.com")) {
      const desc =
        document.querySelector('[data-e2e="browse-video-desc"]') ||
        document.querySelector('[data-e2e="video-desc"]');
      if (desc && desc.textContent && desc.textContent.trim()) raw = desc.textContent.trim();
    }
    if (!raw) {
      const og = document.querySelector('meta[property="og:title"]');
      if (og && og.getAttribute("content")) raw = og.getAttribute("content").trim();
    }
    if (!raw) raw = document.title || "";
    return sanitizeFilenameStem(raw);
  }

  function filenameForItem(item) {
    if (item && item.filename) return item.filename;
    // Inside cross-origin player iframes, document.title is often a hex video hash — let
    // background.js resolve the real top-level browser tab title instead!
    if (!IS_TOP) return null;
    const stem = extractCleanPageTitle();
    if (!stem || /^[a-f0-9]{20,}$/i.test(stem)) return null;
    let ext = "mp4";
    const eff = ((item && (item.effMime || item.ct)) || "").toLowerCase();
    if (item && item.mediaRole === "audio") {
      ext = eff.includes("webm") ? "weba" : eff.includes("mpeg") ? "mp3" : "m4a";
    } else if (eff.includes("webm") && !(item && item.audio_url)) {
      ext = "webm";
    }
    return `${stem}.${ext}`;
  }

  function findVideoSrc(preferredEl) {
    const list = preferredEl ? [preferredEl, ...document.querySelectorAll("video, audio")] : [...document.querySelectorAll("video, audio")];
    for (const v of list) {
      if (!v) continue;
      const s = v.currentSrc || v.src;
      if (s && /^https?:\/\//i.test(s)) return s;
      for (const srcEl of v.querySelectorAll("source")) {
        if (srcEl.src && /^https?:\/\//i.test(srcEl.src)) return srcEl.src;
      }
    }
    return null;
  }

  function isFullscreenActive() {
    return !!(document.fullscreenElement || document.webkitFullscreenElement || document.mozFullScreenElement);
  }

  function detectFixedHeaderBottom() {
    if (!document.elementsFromPoint) return 0;
    const vw = document.documentElement.clientWidth || window.innerWidth || 0;
    const vh = document.documentElement.clientHeight || window.innerHeight || 0;
    if (!vw || !vh) return 0;
    const maxHdrH = Math.min(140, vh * 0.25);
    let maxBottom = 0;
    const sampleXs = [Math.floor(vw * 0.25), Math.floor(vw * 0.5), Math.floor(vw * 0.75)];
    for (const sx of sampleXs) {
      let els;
      try {
        els = document.elementsFromPoint(sx, 4);
      } catch {
        continue;
      }
      for (const el of els) {
        if (!el || el === hostEl || el === document.documentElement || el === document.body) continue;
        const cs = window.getComputedStyle(el);
        if ((cs.position === "fixed" || cs.position === "sticky") && parseFloat(cs.opacity || "1") >= 0.85) {
          const r = el.getBoundingClientRect();
          if (r.width >= vw * 0.65 && r.top <= 12 && r.bottom > maxBottom && r.bottom <= maxHdrH) {
            maxBottom = Math.round(r.bottom);
          }
        }
      }
    }
    return maxBottom;
  }

  function observeVideoElement(v) {
    if (!v || observedVideos.has(v)) return;
    observedVideos.add(v);
    if (videoResizeObserver) {
      try {
        videoResizeObserver.observe(v);
      } catch {}
    }
    if (videoIntersectObserver) {
      try {
        videoIntersectObserver.observe(v);
      } catch {}
    }
  }

  function pickActiveVideo() {
    const vw = document.documentElement.clientWidth || window.innerWidth || 0;
    const vh = document.documentElement.clientHeight || window.innerHeight || 0;
    if (!vw || !vh) return null;

    const videos = document.querySelectorAll("video");
    let best = null;
    let bestScore = 0;

    for (const v of videos) {
      observeVideoElement(v);
      const cs = window.getComputedStyle(v);
      if (cs.display === "none" || cs.visibility === "hidden" || parseFloat(cs.opacity || "1") < 0.05) {
        continue;
      }
      const r = v.getBoundingClientRect();
      if (r.width < 160 || r.height < 90) continue;

      const visLeft = Math.max(0, r.left);
      const visTop = Math.max(0, r.top);
      const visRight = Math.min(vw, r.right);
      const visBottom = Math.min(vh, r.bottom);
      const visW = visRight - visLeft;
      const visH = visBottom - visTop;
      if (visW < 120 || visH < 70) continue;
      if (visibleMap.has(v) && visibleMap.get(v) === false && visH < 120) continue;

      let score = visW * visH;
      if (!v.paused && !v.ended && v.readyState >= 2) score *= 3.0;
      if (
        lastPointer.x >= r.left &&
        lastPointer.x <= r.right &&
        lastPointer.y >= r.top &&
        lastPointer.y <= r.bottom
      ) {
        score *= 1.65;
      }
      if (v.currentSrc || v.src) score *= 1.2;

      if (score > bestScore) {
        bestScore = score;
        best = v;
      }
    }
    return best;
  }

  function hasAudioElement() {
    return document.querySelectorAll("audio").length > 0;
  }

  function ensureShadowPanel() {
    if (hostEl && shadowRoot && anchorEl) return hostEl;
    const mountTarget = document.documentElement || document.body;
    if (!mountTarget) return null;

    hostEl = document.createElement("div");
    hostEl.id = "veloxdm-panel-host";
    hostEl.setAttribute("data-veloxdm-ui", "1");
    hostEl.style.cssText =
      "all:initial!important;position:fixed!important;left:0!important;top:0!important;width:0!important;height:0!important;z-index:2147483647!important;pointer-events:none!important;overflow:visible!important;display:block!important;";

    shadowRoot = hostEl.attachShadow({ mode: "closed" });

    const style = document.createElement("style");
    style.textContent = `
      *, *::before, *::after {
        box-sizing: border-box;
        margin: 0;
        padding: 0;
        font-family: "Segoe UI", -apple-system, BlinkMacSystemFont, Roboto, Arial, sans-serif;
        -webkit-font-smoothing: antialiased;
      }
      .vdm-anchor {
        position: fixed;
        left: 0;
        top: 0;
        z-index: 2147483647;
        pointer-events: none;
        display: none;
        user-select: none;
        will-change: transform;
      }
      .vdm-anchor.visible {
        display: block;
      }
      .vdm-bar {
        pointer-events: auto;
        display: inline-flex;
        align-items: center;
        height: 28px;
        background: linear-gradient(180deg, #ffffff 0%, #f1f5f9 100%);
        border: 1px solid #94a3b8;
        border-radius: 5px;
        box-shadow: 0 3px 12px rgba(15, 23, 42, 0.28);
        overflow: hidden;
        white-space: nowrap;
        color: #0f172a;
      }
      .vdm-btn-main {
        appearance: none;
        border: 0;
        background: transparent;
        color: #0f172a;
        height: 26px;
        padding: 0 9px 0 7px;
        display: inline-flex;
        align-items: center;
        gap: 6px;
        font-size: 12px;
        font-weight: 600;
        line-height: 1;
        cursor: pointer;
        white-space: nowrap;
        transition: background 120ms ease;
      }
      .vdm-btn-main:hover {
        background: #e0f2fe;
        color: #0369a1;
      }
      .vdm-icon {
        width: 16px;
        height: 16px;
        border-radius: 3px;
        background: #16a34a;
        color: #ffffff;
        display: inline-flex;
        align-items: center;
        justify-content: center;
        flex-shrink: 0;
      }
      .vdm-badge {
        display: none;
        align-items: center;
        justify-content: center;
        min-width: 16px;
        height: 16px;
        padding: 0 4px;
        border-radius: 999px;
        background: #2563eb;
        color: #ffffff;
        font-size: 10px;
        font-weight: 700;
        line-height: 1;
        flex-shrink: 0;
      }
      .vdm-badge.show {
        display: inline-flex;
      }
      .vdm-sep {
        width: 1px;
        height: 18px;
        background: #cbd5e1;
        flex-shrink: 0;
      }
      .vdm-btn-icon {
        appearance: none;
        border: 0;
        background: transparent;
        color: #334155;
        width: 24px;
        height: 26px;
        display: inline-flex;
        align-items: center;
        justify-content: center;
        cursor: pointer;
        font-size: 12px;
        line-height: 1;
        flex-shrink: 0;
        transition: background 120ms ease, color 120ms ease;
      }
      .vdm-btn-icon:hover {
        background: #e2e8f0;
        color: #0f172a;
      }
      .vdm-btn-close:hover {
        background: #fee2e2;
        color: #b91c1c;
      }
      .vdm-dropdown {
        display: none;
        pointer-events: auto;
        position: absolute;
        right: 0;
        top: calc(100% + 4px);
        width: 344px;
        max-width: calc(100vw - 16px);
        max-height: 270px;
        overflow-y: auto;
        background: #ffffff;
        border: 1px solid #94a3b8;
        border-radius: 6px;
        box-shadow: 0 10px 28px rgba(15, 23, 42, 0.3);
        padding: 6px;
        color: #0f172a;
      }
      .vdm-anchor.flip-up .vdm-dropdown {
        top: auto;
        bottom: calc(100% + 4px);
      }
      .vdm-dropdown.open {
        display: block;
      }
      .vdm-dd-head {
        display: flex;
        align-items: center;
        justify-content: space-between;
        gap: 8px;
        padding: 2px 2px 6px 2px;
        margin-bottom: 5px;
        border-bottom: 1px solid #e2e8f0;
      }
      .vdm-dd-title {
        flex: 1;
        min-width: 0;
        font-size: 11px;
        font-weight: 600;
        color: #334155;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
      }
      .vdm-scan-btn {
        appearance: none;
        border: 1px solid #bfdbfe;
        background: #eff6ff;
        color: #1d4ed8;
        border-radius: 4px;
        height: 22px;
        padding: 0 8px;
        font-size: 11px;
        font-weight: 600;
        cursor: pointer;
        flex-shrink: 0;
        white-space: nowrap;
      }
      .vdm-scan-btn:hover {
        background: #dbeafe;
      }
      .vdm-list {
        display: flex;
        flex-direction: column;
        gap: 4px;
      }
      .vdm-row {
        appearance: none;
        width: 100%;
        display: flex;
        align-items: center;
        justify-content: space-between;
        gap: 8px;
        padding: 6px 8px;
        background: #f8fafc;
        border: 1px solid #e2e8f0;
        border-radius: 4px;
        color: #0f172a;
        cursor: pointer;
        text-align: left;
        transition: background 100ms ease, border-color 100ms ease;
      }
      .vdm-row:hover {
        background: #eff6ff;
        border-color: #93c5fd;
      }
      .vdm-row-left {
        display: flex;
        align-items: center;
        gap: 6px;
        flex: 1;
        min-width: 0;
      }
      .vdm-tag {
        display: inline-flex;
        align-items: center;
        justify-content: center;
        padding: 2px 5px;
        border-radius: 3px;
        background: #dbeafe;
        color: #1d4ed8;
        font-size: 10px;
        font-weight: 700;
        line-height: 1.1;
        flex-shrink: 0;
        text-transform: uppercase;
      }
      .vdm-tag.audio {
        background: #ccfbf1;
        color: #0f766e;
      }
      .vdm-tag.manifest {
        background: #fae8ff;
        color: #86198f;
      }
      .vdm-row-text {
        flex: 1;
        min-width: 0;
        font-size: 11.5px;
        font-weight: 500;
        color: #1e293b;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
      }
      .vdm-row-go {
        font-size: 10.5px;
        font-weight: 700;
        color: #16a34a;
        flex-shrink: 0;
      }
      .vdm-empty {
        padding: 8px 4px;
        font-size: 11.5px;
        color: #64748b;
        text-align: center;
      }
    `;

    anchorEl = document.createElement("div");
    anchorEl.className = "vdm-anchor";

    barEl = document.createElement("div");
    barEl.className = "vdm-bar";

    const btnMain = document.createElement("button");
    btnMain.type = "button";
    btnMain.className = "vdm-btn-main";
    btnMain.title = "Download video with VeloxDM";

    const iconWrap = document.createElement("span");
    iconWrap.className = "vdm-icon";
    iconWrap.innerHTML =
      '<svg width="11" height="11" viewBox="0 0 16 16" fill="none" xmlns="http://www.w3.org/2000/svg"><path d="M8 2v8m0 0l-3.5-3.5M8 10l3.5-3.5M3 13.5h10" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>';

    const lblSpan = document.createElement("span");
    lblSpan.textContent = "Download this video";

    badgeEl = document.createElement("span");
    badgeEl.className = "vdm-badge";

    btnMain.append(iconWrap, lblSpan, badgeEl);

    const sep1 = document.createElement("span");
    sep1.className = "vdm-sep";

    const btnDrop = document.createElement("button");
    btnDrop.type = "button";
    btnDrop.className = "vdm-btn-icon";
    btnDrop.title = "Choose quality / stream";
    btnDrop.innerHTML =
      '<svg width="10" height="10" viewBox="0 0 12 12" fill="none"><path d="M2.5 4.25L6 7.75L9.5 4.25" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/></svg>';

    const sep2 = document.createElement("span");
    sep2.className = "vdm-sep";

    const btnClose = document.createElement("button");
    btnClose.type = "button";
    btnClose.className = "vdm-btn-icon vdm-btn-close";
    btnClose.title = "Hide panel for this video";
    btnClose.innerHTML =
      '<svg width="10" height="10" viewBox="0 0 12 12" fill="none"><path d="M3 3l6 6M9 3L3 9" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>';

    dropdownEl = document.createElement("div");
    dropdownEl.className = "vdm-dropdown";

    btnMain.onclick = (e) => {
      e.stopPropagation();
      // Exact IDM behavior: if multiple quality/format options exist, open the quality picker menu;
      // if a single direct stream exists, immediately trigger VeloxDM's "Download File Info" dialog.
      if (detectedStreams.length > 1) {
        panelOpen = !panelOpen;
        if (panelOpen) {
          renderDropdown();
          dropdownEl.classList.add("open");
        } else {
          dropdownEl.classList.remove("open");
        }
        updatePanelPosition();
        return;
      }
      if (detectedStreams.length === 1) {
        sendVideo(detectedStreams[0]);
        return;
      }
      const domSrc = findVideoSrc(activeVideo);
      if (domSrc) {
        sendVideo({ url: domSrc, kind: "direct" });
        return;
      }
      api.runtime.sendMessage({ type: "scanPageStreams", url: location.href }, (resp) => {
        void api.runtime.lastError;
        if (resp && Array.isArray(resp.items) && resp.items.length > 0) {
          detectedStreams = resp.items;
          updateBadge();
          if (detectedStreams.length === 1) {
            sendVideo(detectedStreams[0]);
            return;
          }
        }
        panelOpen = true;
        renderDropdown();
        dropdownEl.classList.add("open");
        updatePanelPosition();
      });
    };

    btnDrop.onclick = (e) => {
      e.stopPropagation();
      panelOpen = !panelOpen;
      if (panelOpen) {
        renderDropdown();
        dropdownEl.classList.add("open");
      } else {
        dropdownEl.classList.remove("open");
      }
      updatePanelPosition();
    };

    btnClose.onclick = (e) => {
      e.stopPropagation();
      dismissedForUrl = location.href;
      panelOpen = false;
      dropdownEl.classList.remove("open");
      anchorEl.classList.remove("visible");
    };

    barEl.append(btnMain, sep1, btnDrop, sep2, btnClose);
    anchorEl.append(barEl, dropdownEl);
    shadowRoot.append(style, anchorEl);
    mountTarget.appendChild(hostEl);
    return hostEl;
  }

  function updateBadge() {
    if (!badgeEl) return;
    if (detectedStreams.length > 0) {
      badgeEl.textContent = String(detectedStreams.length);
      badgeEl.classList.add("show");
    } else {
      badgeEl.textContent = "";
      badgeEl.classList.remove("show");
    }
  }

  function sendVideo(item) {
    const hdrs = { ...(item.headers || {}) };
    if (!Object.keys(hdrs).some((k) => k.toLowerCase() === "referer")) {
      hdrs.Referer = location.href;
    }
    if (ORIGIN && ORIGIN !== "null" && !Object.keys(hdrs).some((k) => k.toLowerCase() === "origin")) {
      hdrs.Origin = ORIGIN;
    }
    api.runtime.sendMessage({
      type: "sendToVelox",
      payload: {
        url: item.url,
        audio_url: item.audio_url || null,
        filename: filenameForItem(item),
        kind: item.kind || null,
        mirrors: item.mirrors || null,
        sabr: item.sabr || null,
        headers: hdrs
      }
    });
    panelOpen = false;
    if (dropdownEl) dropdownEl.classList.remove("open");
  }

  function renderDropdown() {
    if (!dropdownEl) return;
    dropdownEl.textContent = "";

    const head = document.createElement("div");
    head.className = "vdm-dd-head";

    const titleEl = document.createElement("div");
    titleEl.className = "vdm-dd-title";
    titleEl.textContent = extractCleanPageTitle() || "Detected Media Streams";

    const scanBtn = document.createElement("button");
    scanBtn.type = "button";
    scanBtn.className = "vdm-scan-btn";
    scanBtn.textContent = "Scan Page";
    scanBtn.onclick = (e) => {
      e.stopPropagation();
      scanBtn.textContent = "Scanning...";
      scanBtn.disabled = true;
      try {
        window.postMessage({ __veloxRescanYt: true }, ORIGIN === "null" ? "*" : ORIGIN);
      } catch {}
      setTimeout(() => {
        api.runtime.sendMessage({ type: "scanPageStreams", url: location.href }, (resp) => {
          void api.runtime.lastError;
          if (resp && Array.isArray(resp.items)) {
            detectedStreams = resp.items;
            updateBadge();
          }
          renderDropdown();
        });
      }, 160);
    };

    head.append(titleEl, scanBtn);
    dropdownEl.appendChild(head);

    const listWrap = document.createElement("div");
    listWrap.className = "vdm-list";

    const items = [...detectedStreams];
    if (!items.length) {
      const domSrc = findVideoSrc(activeVideo);
      if (domSrc) {
        items.push({ url: domSrc, kind: "direct", mediaRole: "video", label: "HTML5 Video (MP4)" });
      }
    }

    if (!items.length) {
      const empty = document.createElement("div");
      empty.className = "vdm-empty";
      empty.textContent = "Press Play or click Scan Page to detect video qualities.";
      listWrap.appendChild(empty);
    } else {
      for (const item of items) {
        const row = document.createElement("button");
        row.type = "button";
        row.className = "vdm-row";
        row.title = item.url;

        const left = document.createElement("div");
        left.className = "vdm-row-left";

        const tag = document.createElement("span");
        tag.className = "vdm-tag";
        if (item.mediaRole === "audio") tag.classList.add("audio");
        else if (item.mediaRole === "manifest") tag.classList.add("manifest");
        tag.textContent =
          item.kind === "hls"
            ? "HLS"
            : item.kind === "dash"
            ? "DASH"
            : item.mediaRole === "audio"
            ? "AUDIO"
            : "VIDEO";

        const txt = document.createElement("span");
        txt.className = "vdm-row-text";
        txt.textContent = item.label || item.url;

        left.append(tag, txt);

        const go = document.createElement("span");
        go.className = "vdm-row-go";
        go.textContent = "GET";

        row.append(left, go);
        row.onclick = (e) => {
          e.stopPropagation();
          sendVideo(item);
        };
        listWrap.appendChild(row);
      }
    }

    dropdownEl.appendChild(listWrap);
  }

  function updatePanelPosition() {
    rafPending = false;
    checkSpaNavigation();

    if (dismissedForUrl === location.href || isFullscreenActive()) {
      if (anchorEl) anchorEl.classList.remove("visible");
      return;
    }

    const vid = pickActiveVideo();
    activeVideo = vid;

    const shouldShow = !!vid || (IS_TOP && (detectedStreams.length > 0 || hasAudioElement()));
    if (!shouldShow) {
      if (anchorEl) anchorEl.classList.remove("visible");
      return;
    }

    ensureShadowPanel();
    if (!anchorEl || !barEl) return;

    anchorEl.classList.add("visible");
    updateBadge();

    const vw = document.documentElement.clientWidth || window.innerWidth || 0;
    const vh = document.documentElement.clientHeight || window.innerHeight || 0;
    const barW = Math.ceil(barEl.offsetWidth || 196);
    const barH = Math.ceil(barEl.offsetHeight || 28);
    const headerBottom = detectFixedHeaderBottom();

    let x;
    let y;

    if (vid) {
      const r = vid.getBoundingClientRect();
      const visRight = Math.min(vw - 8, r.right);
      const aboveTop = r.top - barH - 4;
      if (aboveTop >= headerBottom + 4) {
        // Classic IDM placement: neatly perched just above the video player's top-right edge.
        x = visRight - barW;
        y = aboveTop;
      } else {
        // Video reaches site header (YouTube watch / TikTok player): tuck cleanly inside top-right corner.
        x = visRight - barW - 8;
        y = Math.max(r.top, headerBottom) + 8;
      }
    } else {
      x = vw - barW - 12;
      y = headerBottom + 10;
    }

    x = Math.round(Math.max(8, Math.min(x, vw - barW - 8)));
    y = Math.round(Math.max(8, Math.min(y, vh - barH - 8)));

    anchorEl.style.transform = `translate3d(${x}px, ${y}px, 0)`;

    if (y + barH + 260 > vh && y > 280) {
      anchorEl.classList.add("flip-up");
    } else {
      anchorEl.classList.remove("flip-up");
    }
  }

  function schedulePosition() {
    if (rafPending) return;
    rafPending = true;
    requestAnimationFrame(updatePanelPosition);
  }

  function checkSpaNavigation() {
    if (location.href !== lastUrl) {
      lastUrl = location.href;
      dismissedForUrl = null;
      panelOpen = false;
      detectedStreams = [];
      if (dropdownEl) dropdownEl.classList.remove("open");
      updateBadge();
      if (IS_TOP) {
        api.runtime.sendMessage({ type: "spaNavigated", url: location.href }, () => {
          void api.runtime.lastError;
        });
        if ((location.hostname || "").toLowerCase().includes("youtube.com")) {
          setTimeout(() => {
            try {
              window.postMessage({ __veloxRescanYt: true }, ORIGIN === "null" ? "*" : ORIGIN);
            } catch {}
          }, 500);
        }
      }
    }
  }

  function collectSelectedLinks() {
    const sel = window.getSelection ? window.getSelection() : null;
    const seen = new Set();
    const out = [];
    const pushUrl = (u) => {
      if (u && /^https?:\/\//i.test(u) && !seen.has(u)) {
        seen.add(u);
        out.push(u);
      }
    };
    if (!sel || sel.rangeCount === 0) return out;
    for (const a of document.querySelectorAll("a[href]")) {
      try {
        if (sel.containsNode(a, true)) pushUrl(a.href);
      } catch {}
    }
    for (const area of document.querySelectorAll("area[href]")) {
      try {
        if (sel.containsNode(area, true)) pushUrl(area.href);
      } catch {}
    }
    const text = sel.toString() || "";
    const re = /\bhttps?:\/\/[^\s"'<>()]+/gi;
    let m;
    while ((m = re.exec(text)) !== null) {
      pushUrl(m[0]);
    }
    return out;
  }

  api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (msg && msg.type === "veloxTabMedia" && Array.isArray(msg.items)) {
      detectedStreams = msg.items;
      updateBadge();
      if (panelOpen) renderDropdown();
      schedulePosition();
      return false;
    }
    if (msg && msg.type === "getSelectedLinks") {
      sendResponse({ links: collectSelectedLinks() });
      return true;
    }
    if (msg && msg.type === "getPageMeta") {
      sendResponse({ title: extractCleanPageTitle(), url: location.href });
      return true;
    }
    if (msg && msg.type === "rescanYt") {
      try {
        window.postMessage({ __veloxRescanYt: true }, ORIGIN === "null" ? "*" : ORIGIN);
      } catch {}
      sendResponse({ ok: true });
      return true;
    }
    if (msg && msg.type === "relayFetch" && msg.url) {
      (async () => {
        try {
          const safeHeaders = {};
          for (const [k, v] of Object.entries(msg.headers || {})) {
            const low = String(k).toLowerCase();
            if (
              low === "origin" ||
              low === "referer" ||
              low === "cookie" ||
              low === "user-agent" ||
              low === "host" ||
              low === "connection" ||
              low === "content-length" ||
              low.startsWith("sec-")
            ) {
              continue;
            }
            safeHeaders[k] = String(v);
          }
          const resp = await fetch(msg.url, { headers: safeHeaders, credentials: "include" });
          const ab = await resp.arrayBuffer();
          if (ab.byteLength > 32 * 1024 * 1024) {
            sendResponse({ ok: false, status: resp.status, error: "relay payload exceeds 32 MiB limit" });
            return;
          }
          const bytes = new Uint8Array(ab);
          let bin = "";
          const chunk = 0x8000;
          for (let i = 0; i < bytes.length; i += chunk) {
            bin += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
          }
          sendResponse({
            ok: resp.ok,
            status: resp.status,
            contentType: resp.headers.get("content-type") || "",
            bodyB64: btoa(bin)
          });
        } catch (err) {
          sendResponse({ ok: false, status: 0, error: String(err && err.message ? err.message : err) });
        }
      })();
      return true;
    }
    return false;
  });

  function initObservers() {
    if (typeof ResizeObserver !== "undefined") {
      videoResizeObserver = new ResizeObserver(schedulePosition);
    }
    if (typeof IntersectionObserver !== "undefined") {
      videoIntersectObserver = new IntersectionObserver(
        (entries) => {
          for (const e of entries) {
            visibleMap.set(e.target, e.isIntersecting);
          }
          schedulePosition();
        },
        { threshold: [0, 0.15, 0.5] }
      );
    }

    window.addEventListener("scroll", schedulePosition, { passive: true, capture: true });
    window.addEventListener("resize", schedulePosition, { passive: true });
    window.addEventListener("popstate", schedulePosition);
    window.addEventListener("hashchange", schedulePosition);
    let insertKeyHeld = false;
    window.addEventListener("keydown", (ev) => {
      if (ev.key === "Alt" && !ev.repeat) {
        api.runtime.sendMessage({ type: "altKeyState", pressed: true }, () => void api.runtime.lastError);
      } else if (ev.key === "Insert" && !ev.repeat) {
        insertKeyHeld = true;
        api.runtime.sendMessage({ type: "insertKeyState", pressed: true }, () => void api.runtime.lastError);
      }
    }, true);
    window.addEventListener("keyup", (ev) => {
      if (ev.key === "Alt") {
        api.runtime.sendMessage({ type: "altKeyState", pressed: false }, () => void api.runtime.lastError);
      } else if (ev.key === "Insert") {
        insertKeyHeld = false;
        api.runtime.sendMessage({ type: "insertKeyState", pressed: false }, () => void api.runtime.lastError);
      }
    }, true);
    window.addEventListener("blur", () => {
      insertKeyHeld = false;
      api.runtime.sendMessage({ type: "altKeyState", pressed: false }, () => void api.runtime.lastError);
      api.runtime.sendMessage({ type: "insertKeyState", pressed: false }, () => void api.runtime.lastError);
    });
    // IDM SpecialKeys `Insert`-hold capture: hand single-use download links to VeloxDM BEFORE browser requests them.
    document.addEventListener(
      "click",
      (ev) => {
        if (!insertKeyHeld || ev.altKey) return;
        const target = ev.target && ev.target.closest ? ev.target.closest("a[href], area[href]") : null;
        if (!target || !target.href) return;
        const href = String(target.href);
        if (!/^(?:https?|ftp):\/\//i.test(href)) return;
        ev.preventDefault();
        ev.stopPropagation();
        const dlName = target.getAttribute("download");
        api.runtime.sendMessage(
          {
            type: "forceInterceptClick",
            url: href,
            filename: dlName && dlName.trim() ? dlName.trim() : null,
            referrer: location.href
          },
          () => void api.runtime.lastError
        );
      },
      true
    );
    document.addEventListener("fullscreenchange", schedulePosition);
    document.addEventListener("webkitfullscreenchange", schedulePosition);
    document.addEventListener("yt-navigate-finish", schedulePosition);
    document.addEventListener("play", schedulePosition, true);
    document.addEventListener("loadedmetadata", schedulePosition, true);

    let lastMoveTs = 0;
    document.addEventListener(
      "pointermove",
      (ev) => {
        const now = Date.now();
        if (now - lastMoveTs < 180) return;
        lastMoveTs = now;
        lastPointer.x = ev.clientX;
        lastPointer.y = ev.clientY;
        if (document.querySelectorAll("video").length > 1) {
          schedulePosition();
        }
      },
      { passive: true }
    );

    document.addEventListener(
      "click",
      (ev) => {
        if (!panelOpen || !hostEl) return;
        const path = ev.composedPath ? ev.composedPath() : [];
        if (!path.includes(hostEl)) {
          panelOpen = false;
          if (dropdownEl) dropdownEl.classList.remove("open");
        }
      },
      true
    );

    let mutTimer = null;
    const mut = new MutationObserver(() => {
      if (mutTimer) return;
      mutTimer = window.setTimeout(() => {
        mutTimer = null;
        schedulePosition();
      }, 220);
    });
    if (document.documentElement) {
      mut.observe(document.documentElement, { childList: true, subtree: true });
    }

    api.runtime.sendMessage({ type: "getTabMediaSelf" }, (resp) => {
      if (api.runtime.lastError) return;
      if (resp && Array.isArray(resp.items)) {
        detectedStreams = resp.items;
      }
      schedulePosition();
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", initObservers, { once: true });
  } else {
    initObservers();
  }
})();
