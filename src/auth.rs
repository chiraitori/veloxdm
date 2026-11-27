use crate::models::SiteCredential;
use base64::Engine as _;
use md5::Md5;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use url::Url;

/// Builds an HTTP Basic Authorization header value (`Basic <base64>`).
pub fn basic_auth_header(username: &str, password: &str) -> String {
    let raw = format!("{}:{}", username, password);
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
    )
}

/// Parses a `WWW-Authenticate: Digest ...` challenge and computes an RFC 7616
/// MD5 or SHA-256 `Authorization: Digest ...` response header.
pub fn digest_auth_header(
    www_authenticate: &str,
    method: &str,
    uri_path_and_query: &str,
    username: &str,
    password: &str,
    nc_count: u32,
) -> Option<String> {
    let trimmed = www_authenticate.trim();
    let body = trimmed
        .strip_prefix("Digest ")
        .or_else(|| trimmed.strip_prefix("digest "))?;

    let params = parse_digest_params(body);
    let realm = params.get("realm")?;
    let nonce = params.get("nonce")?;
    let algo = params
        .get("algorithm")
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| "MD5".to_string());
    let qop = params.get("qop").map(|q| {
        if q.split(',').any(|p| p.trim() == "auth") {
            "auth".to_string()
        } else {
            q.split(',').next().unwrap_or("auth").trim().to_string()
        }
    });
    let opaque = params.get("opaque");

    let use_sha256 = algo.starts_with("SHA-256");
    let hash_fn = |input: &str| -> String {
        if use_sha256 {
            hex::encode(Sha256::digest(input.as_bytes()))
        } else {
            hex::encode(Md5::digest(input.as_bytes()))
        }
    };

    let cnonce = format!("{:016x}", uuid::Uuid::new_v4().as_u128() as u64);
    let nc = format!("{:08x}", nc_count.max(1));

    let mut ha1 = hash_fn(&format!("{}:{}:{}", username, realm, password));
    if algo.ends_with("-SESS") {
        ha1 = hash_fn(&format!("{}:{}:{}", ha1, nonce, cnonce));
    }
    let ha2 = hash_fn(&format!("{}:{}", method, uri_path_and_query));

    let response = if let Some(ref q) = qop {
        hash_fn(&format!("{}:{}:{}:{}:{}:{}", ha1, nonce, nc, cnonce, q, ha2))
    } else {
        hash_fn(&format!("{}:{}:{}", ha1, nonce, ha2))
    };

    let mut header = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\"",
        username, realm, nonce, uri_path_and_query, response
    );
    if params.contains_key("algorithm") {
        header.push_str(&format!(", algorithm={}", algo));
    }
    if let Some(q) = qop {
        header.push_str(&format!(", qop={}, nc={}, cnonce=\"{}\"", q, nc, cnonce));
    }
    if let Some(op) = opaque {
        header.push_str(&format!(", opaque=\"{}\"", op));
    }
    Some(header)
}

fn parse_digest_params(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        let k_start = i;
        while i < chars.len() && chars[i] != '=' {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let key: String = chars[k_start..i].iter().collect();
        i += 1; // skip '='
        let val = if i < chars.len() && chars[i] == '"' {
            i += 1;
            let v_start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let s: String = chars[v_start..i].iter().collect();
            if i < chars.len() {
                i += 1;
            }
            s
        } else {
            let v_start = i;
            while i < chars.len() && chars[i] != ',' {
                i += 1;
            }
            chars[v_start..i].iter().collect::<String>().trim().to_string()
        };
        map.insert(key.trim().to_ascii_lowercase(), val);
    }
    map
}

/// Case-insensitive glob wildcard matcher supporting `*` and `?` (used for IDM URL exclusions & site logins).
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Finds the first matching site login credential for a URL (host or host/path wildcard).
pub fn match_site_credential<'a>(
    url_str: &str,
    creds: &'a [SiteCredential],
) -> Option<&'a SiteCredential> {
    let parsed = Url::parse(url_str).ok()?;
    let host = parsed.host_str().unwrap_or("");
    let host_and_path = format!("{}{}", host, parsed.path());

    creds.iter().find(|c| {
        let pat = c.host_pattern.trim();
        if pat.is_empty() {
            return false;
        }
        wildcard_match(pat, host)
            || wildcard_match(pat, &host_and_path)
            || wildcard_match(pat, url_str)
    })
}

/// Parses Netscape `cookies.txt` export and builds a `Cookie:` header for matching `url_str`.
pub fn cookies_header_from_netscape(cookies_txt: &str, url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let path = parsed.path();
    let mut pairs = Vec::new();

    for line in cookies_txt.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = l.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let domain = cols[0].trim_start_matches('.').to_ascii_lowercase();
        let c_path = cols[2];
        let name = cols[5];
        let val = cols[6];
        if (host == domain || host.ends_with(&format!(".{}", domain))) && path.starts_with(c_path) {
            pairs.push(format!("{}={}", name, val));
        }
    }

    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

/// Returns the platform application state directory (`%LOCALAPPDATA%\VeloxDM` on Windows).
pub fn default_state_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    base.join("VeloxDM")
}

/// Firefox WebExtension Gecko ID matching `browser_extension_firefox/manifest.json`.
pub const FIREFOX_ADDON_ID: &str = "veloxdm@cleanroom.local";

/// Builds the Chromium Native Messaging host manifest JSON (`allowed_origins`).
pub fn build_chromium_native_manifest(
    exe_path: &std::path::Path,
    ext_ids: &[String],
) -> serde_json::Value {
    let origins: Vec<String> = ext_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|id| format!("chrome-extension://{}/", id))
        .collect();
    serde_json::json!({
        "name": "com.veloxdm.host",
        "description": "VeloxDM Chromium Native Messaging Host",
        "path": exe_path,
        "type": "stdio",
        "allowed_origins": origins
    })
}

/// Builds the Mozilla Firefox / LibreWolf Native Messaging host manifest JSON (`allowed_extensions`).
pub fn build_firefox_native_manifest(exe_path: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "name": "com.veloxdm.host",
        "description": "VeloxDM Firefox Native Messaging Host",
        "path": exe_path,
        "type": "stdio",
        "allowed_extensions": [FIREFOX_ADDON_ID]
    })
}

#[cfg(windows)]
fn quiet_reg_cmd() -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("reg");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Registers Native Messaging host manifests for Mozilla Firefox / LibreWolf (`allowed_extensions`)
/// and Chromium browsers — Chrome, Edge, Brave, Vivaldi, Opera, Chromium (`allowed_origins`).
/// Passing empty `ext_id` still registers Firefox & returns the Firefox manifest path.
pub fn register_native_host_manifest(ext_id: &str) -> anyhow::Result<std::path::PathBuf> {
    let exe_path = std::env::current_exe()?;
    let manifest_dir = default_state_dir();
    std::fs::create_dir_all(&manifest_dir)?;

    let ff_path = manifest_dir.join("com.veloxdm.host.firefox.json");
    let ff_manifest = build_firefox_native_manifest(&exe_path);
    std::fs::write(&ff_path, serde_json::to_string_pretty(&ff_manifest)?)?;

    #[cfg(windows)]
    for key in [
        r"HKCU\Software\Mozilla\NativeMessagingHosts\com.veloxdm.host",
        r"HKCU\Software\LibreWolf\NativeMessagingHosts\com.veloxdm.host",
    ] {
        let _ = quiet_reg_cmd()
            .args([
                "add",
                key,
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &ff_path.to_string_lossy(),
                "/f",
            ])
            .status();
    }

    let chrom_ids: Vec<String> = ext_id
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    if chrom_ids.is_empty() {
        return Ok(ff_path);
    }

    let manifest_path = manifest_dir.join("com.veloxdm.host.json");
    let manifest = build_chromium_native_manifest(&exe_path, &chrom_ids);
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;

    #[cfg(windows)]
    {
        for key in [
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.veloxdm.host",
            r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.veloxdm.host",
            r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.veloxdm.host",
            r"HKCU\Software\Vivaldi\NativeMessagingHosts\com.veloxdm.host",
            r"HKCU\Software\Chromium\NativeMessagingHosts\com.veloxdm.host",
            r"HKCU\Software\Opera Software\Opera Stable\NativeMessagingHosts\com.veloxdm.host",
        ] {
            let _ = quiet_reg_cmd()
                .args([
                    "add",
                    key,
                    "/ve",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &manifest_path.to_string_lossy(),
                    "/f",
                ])
                .status();
        }
    }
    Ok(manifest_path)
}

/// Enables or disables automatic launch of VeloxDM at Windows sign-in (`HKCU\...\Run`).
pub fn set_windows_autostart(enabled: bool) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if enabled {
            let exe_path = std::env::current_exe()?;
            let cmd = format!("\"{}\" gui", exe_path.display());
            quiet_reg_cmd()
                .args(["add", RUN_KEY, "/v", "VeloxDM", "/t", "REG_SZ", "/d", &cmd, "/f"])
                .status()?;
        } else {
            let _ = quiet_reg_cmd()
                .args(["delete", RUN_KEY, "/v", "VeloxDM", "/f"])
                .status();
        }
    }
    #[cfg(not(windows))]
    let _ = enabled;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_rfc7616_digest_challenge() {
        let hdr = digest_auth_header(
            "Digest realm=\"testrealm\", qop=\"auth\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
            "GET",
            "/dir/index.html",
            "Mufasa",
            "Circle Of Life",
            1,
        )
        .unwrap();
        assert!(hdr.starts_with("Digest username=\"Mufasa\", realm=\"testrealm\""));
        assert!(hdr.contains("qop=auth, nc=00000001"));
        assert!(hdr.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
    }

    #[test]
    fn wildcard_matching_for_exclusions_and_logins() {
        assert!(wildcard_match("*.windowsupdate.com*", "https://dl.windowsupdate.com/patch.cab"));
        assert!(!wildcard_match("*.windowsupdate.com*", "https://example.com/archive.zip"));
    }

    #[test]
    fn parses_netscape_cookies() {
        let raw = "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tFALSE\t0\tsid\tabc123\n";
        assert_eq!(
            cookies_header_from_netscape(raw, "https://cdn.example.com/files/a.zip").as_deref(),
            Some("sid=abc123")
        );
    }

    #[test]
    fn builds_chromium_and_firefox_native_manifests() {
        let exe = std::path::Path::new(r"C:\VeloxDM\velox.exe");
        let cr = build_chromium_native_manifest(exe, &["abcd".into(), "efgh".into()]);
        assert_eq!(cr["allowed_origins"][0], "chrome-extension://abcd/");
        assert_eq!(cr["allowed_origins"][1], "chrome-extension://efgh/");

        let ff = build_firefox_native_manifest(exe);
        assert_eq!(ff["allowed_extensions"][0], FIREFOX_ADDON_ID);
    }
}
