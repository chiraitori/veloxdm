const api = typeof browser !== "undefined" ? browser : chrome;

function detectBrowserName() {
  const ua = navigator.userAgent || "";
  if (api.runtime.getURL("").startsWith("moz-extension://")) return "Mozilla Firefox";
  if (ua.includes("Edg/")) return "Microsoft Edge";
  if (ua.includes("OPR/")) return "Opera";
  if (ua.includes("Vivaldi/")) return "Vivaldi";
  if (navigator.brave) return "Brave Browser";
  return "Google Chrome / Chromium";
}

function sanitizeTabFilename(tabTitle, item) {
  if (item && item.filename) return item.filename;
  if (!tabTitle) return null;
  const stem = String(tabTitle)
    .replace(/^\(\d+\)\s*/, "")
    .replace(/\s*[-–|·]\s*(?:YouTube|TikTok|Vimeo|Instagram|Facebook)\s*$/i, "")
    .replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 96);
  if (!stem) return null;
  const ext = item && item.mediaRole === "audio" ? "m4a" : "mp4";
  return `${stem}.${ext}`;
}

function renderStreams(listEl, items, tabUrl, tabTitle) {
  listEl.textContent = "";
  if (!items || !items.length) {
    const empty = document.createElement("div");
    empty.className = "empty-msg";
    empty.textContent = "No media streams detected yet. Click Scan Page Media or play a video.";
    listEl.appendChild(empty);
    return;
  }

  items.forEach((item) => {
    const div = document.createElement("div");
    div.className = "stream-item";

    const meta = document.createElement("div");
    meta.className = "stream-meta";

    const titleRow = document.createElement("div");
    titleRow.className = "stream-title-row";

    const badge = document.createElement("span");
    badge.className = "stream-badge";
    if (item.mediaRole === "audio") badge.classList.add("audio");
    else if (item.mediaRole === "manifest") badge.classList.add("manifest");
    badge.textContent =
      item.kind === "hls"
        ? "HLS"
        : item.kind === "dash"
        ? "DASH"
        : item.mediaRole === "audio"
        ? "AUDIO"
        : "VIDEO";

    const labelEl = document.createElement("span");
    labelEl.className = "stream-label";
    labelEl.textContent = item.label || String(item.kind || "media").toUpperCase();
    labelEl.title = labelEl.textContent;

    titleRow.append(badge, labelEl);

    const urlDiv = document.createElement("div");
    urlDiv.className = "stream-url";
    urlDiv.title = item.url;
    urlDiv.textContent = item.url;

    meta.append(titleRow, urlDiv);

    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = "Download";
    btn.addEventListener("click", () => {
      const hdrs = { ...(item.headers || {}) };
      if (tabUrl && !hdrs.Referer) hdrs.Referer = tabUrl;
      api.runtime.sendMessage(
        {
          type: "sendToVelox",
          payload: {
            url: item.url,
            audio_url: item.audio_url || null,
            filename: sanitizeTabFilename(tabTitle, item),
            kind: item.kind || null,
            mirrors: item.mirrors || null,
            sabr: item.sabr || null,
            headers: hdrs
          }
        },
        () => window.close()
      );
    });

    div.append(meta, btn);
    listEl.appendChild(div);
  });
}

document.addEventListener("DOMContentLoaded", async () => {
  const statusEl = document.getElementById("daemon-status");
  const browserTag = document.getElementById("browser-tag");
  const chk = document.getElementById("chk-intercept");
  const listEl = document.getElementById("stream-list");
  const btnScan = document.getElementById("btn-scan");

  if (browserTag) browserTag.textContent = detectBrowserName();
  api.runtime.sendMessage({ type: "syncConfig" });

  api.storage.local.get(["autoIntercept", "apiBase"], async (cfg) => {
    chk.checked = cfg.autoIntercept !== false;
    const base = cfg.apiBase || "http://127.0.0.1:17400/api/v1";
    try {
      const r = await fetch(`${base}/health`);
      if (r.ok) {
        statusEl.textContent = "VeloxDM Online";
        statusEl.classList.add("ok");
      } else {
        throw new Error();
      }
    } catch {
      statusEl.textContent = "Auto-Wake";
      statusEl.classList.add("down");
    }
  });

  chk.addEventListener("change", () => {
    api.storage.local.set({ autoIntercept: chk.checked });
    api.runtime.sendMessage({ type: "setIntercept", enabled: chk.checked });
  });

  const tabs = await new Promise((res) => api.tabs.query({ active: true, currentWindow: true }, res));
  const tab = tabs && tabs[0];
  const tabUrl = tab && tab.url ? tab.url : "";
  const tabTitle = tab && tab.title ? tab.title : "";

  btnScan.addEventListener("click", () => {
    if (!tab || !tabUrl) return;
    btnScan.disabled = true;
    btnScan.textContent = "Scanning...";
    api.runtime.sendMessage(
      { type: "scanPageStreams", tabId: tab.id, url: tabUrl },
      (resp) => {
        btnScan.disabled = false;
        btnScan.textContent = "Scan Page Media";
        if (resp && Array.isArray(resp.items)) {
          renderStreams(listEl, resp.items, tabUrl, tabTitle);
        }
      }
    );
  });

  document.getElementById("btn-grab").addEventListener("click", () => {
    if (!tab || !tabUrl) return;
    api.runtime.sendMessage(
      { type: "grabPage", tabId: tab.id, url: tabUrl },
      () => window.close()
    );
  });

  if (!tab) return;
  api.runtime.sendMessage({ type: "getTabMedia", tabId: tab.id }, (resp) => {
    const items = (resp && resp.items) || [];
    renderStreams(listEl, items, tabUrl, tabTitle);
  });
});
