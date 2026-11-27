(() => {
  const api = typeof browser !== "undefined" ? browser : chrome;
  const params = new URLSearchParams(location.search);
  const host = params.get("host");
  if (host) {
    const msg = document.getElementById("msg");
    if (msg) msg.textContent = `File download from ${host} has been transferred to VeloxDM.`;
  }
  const btn = document.getElementById("btn-close");
  if (btn) {
    btn.addEventListener("click", () => {
      if (history.length > 1) history.back();
      else api.runtime.sendMessage({ type: "closeMyTab" });
    });
  }
  // Auto-close blank download redirect tab cleanly like IDM captured.html
  if (params.get("autoclose") === "1") {
    setTimeout(() => {
      if (history.length > 1) history.back();
      else api.runtime.sendMessage({ type: "closeMyTab" });
    }, 900);
  }
})();
