use crate::models::{AddDownloadRequest, DownloadTask};
use std::collections::HashMap;

/// Parses IDM Export Format 2 (`.ef2`) and plain newline `.txt` URL lists into download requests.
///
/// IDM `.ef2` block format:
/// ```text
/// <
/// https://example.com/file.zip
/// referer: https://example.com/page
/// cookie: sid=123
/// useragent: Mozilla/5.0
/// >
/// ```
pub fn parse_batch_text(content: &str) -> Vec<AddDownloadRequest> {
    let trimmed = content.trim();
    if trimmed.contains("\n<") || trimmed.starts_with('<') {
        let ef2 = parse_ef2(trimmed);
        if !ef2.is_empty() {
            return ef2;
        }
    }

    let mut out = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Support inline pattern expansion inside batch text too (`[01..10]` or `[a..f]`).
        if let Some(expanded) = expand_wildcard_urls(line) {
            for u in expanded {
                out.push(AddDownloadRequest {
                    url: u,
                    start_immediately: Some(true),
                    ..Default::default()
                });
            }
        } else if line.starts_with("http://")
            || line.starts_with("https://")
            || line.starts_with("ftp://")
        {
            out.push(AddDownloadRequest {
                url: line.to_string(),
                start_immediately: Some(true),
                ..Default::default()
            });
        }
    }
    out
}

fn parse_ef2(content: &str) -> Vec<AddDownloadRequest> {
    let mut items = Vec::new();
    let mut in_block = false;
    let mut url: Option<String> = None;
    let mut headers: HashMap<String, String> = HashMap::new();
    let mut username: Option<String> = None;
    let mut password: Option<String> = None;
    let mut method: Option<String> = None;
    let mut post_body: Option<String> = None;

    for raw in content.lines() {
        let line = raw.trim();
        if line == "<" {
            in_block = true;
            url = None;
            headers.clear();
            username = None;
            password = None;
            method = None;
            post_body = None;
            continue;
        }
        if line == ">" {
            if let Some(u) = url.take() {
                if post_body.is_some() && method.is_none() {
                    method = Some("POST".to_string());
                }
                items.push(AddDownloadRequest {
                    url: u,
                    headers: if headers.is_empty() {
                        None
                    } else {
                        Some(headers.clone())
                    },
                    username: username.take(),
                    password: password.take(),
                    method: method.take(),
                    post_body: post_body.take(),
                    start_immediately: Some(true),
                    ..Default::default()
                });
            }
            in_block = false;
            continue;
        }
        if !in_block || line.is_empty() {
            continue;
        }

        if url.is_none()
            && (line.starts_with("http://")
                || line.starts_with("https://")
                || line.starts_with("ftp://"))
        {
            url = Some(line.to_string());
        } else if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            match key.as_str() {
                "referer" => {
                    headers.insert("Referer".to_string(), val);
                }
                "cookie" => {
                    headers.insert("Cookie".to_string(), val);
                }
                "useragent" | "user-agent" => {
                    headers.insert("User-Agent".to_string(), val);
                }
                "username" | "user" => username = Some(val),
                "password" | "pass" => password = Some(val),
                "pd" | "postdata" => {
                    method = Some("POST".to_string());
                    post_body = Some(val);
                }
                "method" => method = Some(val.to_ascii_uppercase()),
                _ => {
                    headers.insert(k.trim().to_string(), val);
                }
            }
        }
    }
    items
}

/// Exports tasks into IDM-compatible `.ef2` text format preserving referer, cookies, `pd:` POST data, and auth.
pub fn export_ef2(tasks: &[DownloadTask]) -> String {
    let mut out = String::new();
    for t in tasks {
        out.push_str("<\r\n");
        out.push_str(&t.url);
        out.push_str("\r\n");
        for (k, v) in &t.headers {
            out.push_str(&format!("{}: {}\r\n", k.to_ascii_lowercase(), v));
        }
        if let Some(pd) = &t.post_body {
            if !pd.is_empty() {
                out.push_str(&format!("pd: {}\r\n", pd));
            }
        }
        if let Some(u) = &t.username {
            out.push_str(&format!("username: {}\r\n", u));
        }
        if let Some(p) = &t.password {
            out.push_str(&format!("password: {}\r\n", p));
        }
        out.push_str(">\r\n");
    }
    out
}

/// Exports tasks as plain newline-delimited `.txt` URL list.
pub fn export_txt(tasks: &[DownloadTask]) -> String {
    tasks
        .iter()
        .map(|t| t.url.as_str())
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Expands IDM-style numeric (`[001..020]`) and alphabetic (`[a..z]`, `[A..F]`) wildcard URLs.
pub fn expand_wildcard_urls(pattern: &str) -> Option<Vec<String>> {
    let num_re = regex::Regex::new(r"\[(\d+)\.\.(\d+)\]").ok()?;
    if let Some(caps) = num_re.captures(pattern) {
        let full = caps.get(0)?;
        let s_raw = &caps[1];
        let e_raw = &caps[2];
        let start: usize = s_raw.parse().ok()?;
        let end: usize = e_raw.parse().ok()?;
        if end < start || end - start > 2000 {
            return None;
        }
        let pad = if s_raw.starts_with('0') && s_raw.len() > 1 {
            s_raw.len()
        } else {
            0
        };
        let pre = &pattern[..full.start()];
        let suf = &pattern[full.end()..];
        let mut urls = Vec::with_capacity(end - start + 1);
        for n in start..=end {
            let token = if pad > 0 {
                format!("{:0w$}", n, w = pad)
            } else {
                n.to_string()
            };
            urls.push(format!("{}{}{}", pre, token, suf));
        }
        return Some(urls);
    }

    let alpha_re = regex::Regex::new(r"\[([a-zA-Z])\.\.([a-zA-Z])\]").ok()?;
    if let Some(caps) = alpha_re.captures(pattern) {
        let full = caps.get(0)?;
        let start = caps[1].as_bytes()[0];
        let end = caps[2].as_bytes()[0];
        if end < start || (start.is_ascii_lowercase() != end.is_ascii_lowercase()) {
            return None;
        }
        let pre = &pattern[..full.start()];
        let suf = &pattern[full.end()..];
        let mut urls = Vec::new();
        for c in start..=end {
            urls.push(format!("{}{}{}", pre, c as char, suf));
        }
        return Some(urls);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_ef2_and_alpha_wildcards() {
        let ef2 = "<\nhttps://example.com/export.php\nreferer: https://example.com/form\ncookie: k=v\npd: id=42&fmt=csv\n>\n";
        let parsed = parse_batch_text(ef2);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].url, "https://example.com/export.php");
        assert_eq!(parsed[0].method.as_deref(), Some("POST"));
        assert_eq!(parsed[0].post_body.as_deref(), Some("id=42&fmt=csv"));
        assert_eq!(
            parsed[0].headers.as_ref().unwrap().get("Referer").map(String::as_str),
            Some("https://example.com/form")
        );

        let alpha = expand_wildcard_urls("https://host/vol_[a..d].rar").unwrap();
        assert_eq!(
            alpha,
            vec![
                "https://host/vol_a.rar",
                "https://host/vol_b.rar",
                "https://host/vol_c.rar",
                "https://host/vol_d.rar",
            ]
        );
    }
}
