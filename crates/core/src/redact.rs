//! Keeps credentials out of the log.

use serde_json::Value;

const HIDDEN: &str = "[hidden]";
const HEADERS: &[&str] = &[
    "authorization", "proxy-authorization", "cookie", "set-cookie", "x-github-otp",
];
const FIELDS: &[&str] = &[
    "token", "access_token", "refresh_token", "client_secret", "password", "secret",
    "private_key", "encrypted_value", "device_code", "pem", "webhook_secret", "encoded_jit_config",
    "temp_clone_token",
];

pub fn header(name: &str, value: &str) -> String {
    let name = name.to_ascii_lowercase();
    if HEADERS.contains(&name.as_str()) {
        HIDDEN.to_owned()
    } else if name == "location" {
        url(value)
    } else {
        value.to_owned()
    }
}

/// Signed download links carry their credential in the query.
pub fn url(url: &str) -> String {
    match url.split_once('?') {
        Some((head, _)) if !url.contains("://api.github.com/") => format!("{head}?{HIDDEN}"),
        _ => url.to_owned(),
    }
}

pub fn path(host: &str, path: &str) -> String {
    match path.split_once('?') {
        Some((head, _)) if host != "api.github.com" && host != "uploads.github.com" => {
            format!("{head}?{HIDDEN}")
        }
        _ => path.to_owned(),
    }
}

/// Pretty JSON with secret fields hidden. Text that is not JSON is shown only
/// when the caller knows it is harmless, so it is replaced by its size here.
pub fn body(bytes: &[u8], truncated: bool, max: usize) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if truncated {
        return "[too large to show]".to_owned();
    }
    let Ok(mut json) = serde_json::from_slice::<Value>(bytes) else {
        return format!("[{} bytes, not JSON]", bytes.len());
    };
    hide(&mut json);
    let mut text = serde_json::to_string_pretty(&json).unwrap_or_default();
    if text.len() > max {
        let cut = (0..=max).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
        text.truncate(cut);
        text.push_str("\n[cut here]");
    }
    text
}

fn hide(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if FIELDS.contains(&key.to_ascii_lowercase().as_str()) && !value.is_null() {
                    *value = Value::String(HIDDEN.to_owned());
                } else {
                    hide(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(hide),
        _ => {}
    }
}

/// `gh pr create --title "x"` becomes `gh pr create`. Everything from the first
/// flag on may hold text or secrets.
pub fn command(args: &[String]) -> Option<String> {
    let mut words = vec!["gh".to_owned()];
    words.extend(args.iter().skip(1).take_while(|a| !a.starts_with('-')).take(2).cloned());
    // `gh api <url>` and `gh secret set <name>` are fine; a third word may not be.
    (words.len() > 1).then(|| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_hidden() {
        assert_eq!(header("Authorization", "token abc"), HIDDEN);
        assert_eq!(header("Accept", "x"), "x");
        let text = body(br#"{"a":[{"token":"abc"}],"Encrypted_Value":"def","title":"ok"}"#, false, 999);
        assert!(!text.contains("abc") && !text.contains("def") && text.contains("ok"));
        assert!(!body(b"client_secret=abc", false, 999).contains("abc"));
        assert!(!path("objects.githubusercontent.com", "/x?sig=abc").contains("abc"));
        assert!(!header("location", "https://x.blob.core.windows.net/a?sig=abc").contains("abc"));
    }

    #[test]
    fn long_text_is_cut_on_a_character() {
        assert!(body("{\"a\":\"ååååååååå\"}".as_bytes(), false, 12).ends_with("[cut here]"));
    }

    #[test]
    fn command_drops_flags() {
        let args = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(command(&args("gh.exe pr create --title x")).unwrap(), "gh pr create");
        assert_eq!(command(&args("gh.exe secret set NAME -b abc")).unwrap(), "gh secret set");
        assert_eq!(command(&args("gh.exe")), None);
    }
}
