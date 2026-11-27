use crate::auth::wildcard_match;
use url::Url;

/// Inspects clipboard text safely and returns a downloadable URL if it matches supported schemes
/// and is not excluded by `excluded_patterns`.
pub fn read_clipboard_download_url(excluded_patterns: &[String]) -> Option<String> {
    let mut cb = arboard::Clipboard::new().ok()?;
    let raw = cb.get_text().ok()?;
    let candidate = raw.trim();
    if candidate.len() > 2048 || candidate.contains('\n') || candidate.contains(' ') {
        return None;
    }
    let parsed = Url::parse(candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "ftp") {
        return None;
    }
    if excluded_patterns
        .iter()
        .any(|pat| wildcard_match(pat, candidate))
    {
        return None;
    }
    Some(candidate.to_string())
}

/// Writes text to the OS clipboard cleanly (used for "Copy URL" / "Copy SHA-256").
pub fn write_clipboard_text(text: &str) -> bool {
    arboard::Clipboard::new()
        .and_then(|mut cb| cb.set_text(text.to_string()))
        .is_ok()
}
