//! Conservative preview classification, not a guarantee that arbitrary secrets
//! can be recognized. No input is copied, logged, or retained by this module.

pub const REDACTED_PREVIEW: &str = "[sensitive content]";
// Increment whenever detection or preview sanitization rules change. Persisted
// previews with an older policy must be checked before their cached status is used.
pub const POLICY_VERSION: u32 = 1;

/// Whether the entire entry's preview should be hidden.
///
/// Explicit credential markers include truncated prefixes, since an old
/// database may contain only a partial preview. Unlabelled passwords and opaque
/// strings use heuristics: hashes/identifiers can be false positives, while weak
/// passwords and natural-language passphrases can be missed.
pub fn is_sensitive(text: &str) -> bool {
    let bytes = text.as_bytes();
    if has_credential_marker(bytes) {
        return true;
    }

    // ASCII runs also find credentials adjacent to Chinese text or the ↵ marker
    // used by old previews. All slices below are bytes, never partial UTF-8 str.
    let mut start = 0;
    while start < bytes.len() {
        if !bytes[start].is_ascii_graphic() {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < bytes.len() && bytes[end].is_ascii_graphic() {
            end += 1;
        }
        if looks_opaque(trim_token(&bytes[start..end])) {
            return true;
        }
        start = end;
    }
    false
}

fn has_credential_marker(bytes: &[u8]) -> bool {
    for (index, &byte) in bytes.iter().enumerate() {
        let rest = &bytes[index..];
        if byte == b':' && rest.starts_with(b"://") && url_has_credentials(&rest[3..]) {
            return true;
        }
        if index > 0 && bytes[index - 1].is_ascii_alphanumeric() {
            let camel_boundary = byte.is_ascii_uppercase()
                && (bytes[index - 1].is_ascii_lowercase()
                    || rest.get(1).is_some_and(u8::is_ascii_lowercase));
            if !camel_boundary {
                continue;
            }
        }
        let known_prefix = match byte {
            b's' => {
                rest.starts_with(b"sk-")
                    || rest.starts_with(b"sk_live_")
                    || rest.starts_with(b"sk_test_")
            }
            b'g' => [
                b"ghp_".as_slice(),
                b"gho_",
                b"ghu_",
                b"ghs_",
                b"ghr_",
                b"github_pat_",
            ]
            .iter()
            .any(|prefix| rest.starts_with(prefix)),
            b'A' => {
                rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA") || rest.starts_with(b"AIza")
            }
            b'x' => rest.starts_with(b"xoxb-") || rest.starts_with(b"xoxp-"),
            b'e' => rest.starts_with(b"eyJ"),
            _ => false,
        };
        if known_prefix {
            return true;
        }
        if byte == b'-' && starts_ignore_case(rest, b"-----BEGIN ") {
            let header = &rest[11..rest.len().min(80)];
            if header
                .windows(7)
                .any(|part| part.eq_ignore_ascii_case(b"PRIVATE"))
            {
                return true;
            }
        }
        if byte.eq_ignore_ascii_case(&b'b') {
            for (marker, basic) in [(b"Bearer".as_slice(), false), (b"Basic".as_slice(), true)] {
                if !starts_ignore_case(rest, marker) {
                    continue;
                }
                let value = skip_layout(rest, marker.len());
                if value == marker.len() {
                    continue;
                }
                let end = rest[value..]
                    .iter()
                    .position(|byte| !byte.is_ascii_graphic())
                    .map_or(rest.len(), |length| value + length);
                let token = trim_token(&rest[value..end]);
                if if basic {
                    base64_contains_colon(token)
                } else {
                    token.len() >= 4
                        && (token.iter().any(|byte| !byte.is_ascii_lowercase())
                            || token.len() >= 16)
                } {
                    return true;
                }
            }
        }
        for label in labels_for_initial(byte) {
            if !starts_ignore_case(rest, label.as_bytes()) {
                continue;
            }
            let after_label = skip_layout(rest, label.len());
            if index >= 2
                && &bytes[index - 2..index] == b"--"
                && !label.bytes().any(|byte| byte.is_ascii_whitespace())
                && after_label > label.len()
            {
                return true;
            }
            let mut separator = label.len();
            if matches!(rest.get(separator), Some(b'\'' | b'"')) {
                separator += 1;
            }
            separator = skip_layout(rest, separator);
            let rest = &rest[separator..];
            if matches!(rest.first(), Some(b'=' | b':'))
                || rest.starts_with("：".as_bytes())
                || rest.starts_with("＝".as_bytes())
            {
                // An empty assignment may be a preview truncated just
                // before the secret, so it is intentionally hidden too.
                return true;
            }
        }
    }
    false
}

fn labels_for_initial(byte: u8) -> &'static [&'static str] {
    match byte.to_ascii_lowercase() {
        b'a' => &[
            "api_key",
            "api-key",
            "api key",
            "apikey",
            "access_token",
            "access-token",
            "access token",
            "access_key",
            "access_key_id",
            "authorization",
        ],
        b'c' => &["client_secret", "client secret"],
        b'i' => &["id_token"],
        b'p' => &[
            "password",
            "passwd",
            "pwd",
            "passphrase",
            "private_key",
            "private key",
        ],
        b'r' => &["refresh_token"],
        b's' => &["secret", "secret_key", "secret_access_key"],
        b't' => &["token"],
        0xe4 => &["令牌"],
        0xe5 => &["密码", "密钥", "口令"],
        0xe7 => &["私钥"],
        _ => &[],
    }
}

fn starts_ignore_case(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn skip_layout(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() {
            index += 1;
        } else if bytes[index..].starts_with("↵".as_bytes()) {
            index += "↵".len();
        } else {
            let width = unicode_whitespace_len(&bytes[index..]);
            if width == 0 {
                break;
            }
            index += width;
        }
    }
    index
}

fn unicode_whitespace_len(bytes: &[u8]) -> usize {
    let width = match bytes.first() {
        Some(0xc2..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        Some(0xf0..=0xf4) => 4,
        _ => return 0,
    };
    // Decode only the next character: validating the entire remaining suffix
    // repeatedly would make long runs of Unicode whitespace quadratic.
    let Some(prefix) = bytes.get(..width) else {
        return 0;
    };
    let Ok(character) = std::str::from_utf8(prefix) else {
        return 0;
    };
    if character.chars().next().is_some_and(char::is_whitespace) {
        width
    } else {
        0
    }
}

fn url_has_credentials(authority: &[u8]) -> bool {
    for &byte in authority {
        match byte {
            b'/' | b'?' | b'#' | b'\'' | b'"' => break,
            b if b.is_ascii_whitespace() => break,
            b'@' => return true,
            _ => {}
        }
    }
    false
}

fn trim_token(mut token: &[u8]) -> &[u8] {
    while matches!(
        token.first(),
        Some(b'\'' | b'"' | b'`' | b'(' | b'[' | b'{' | b'<')
    ) {
        token = &token[1..];
    }
    while matches!(
        token.last(),
        Some(b'\'' | b'"' | b'`' | b')' | b']' | b'}' | b'>' | b',' | b';' | b'.')
    ) {
        token = &token[..token.len() - 1];
    }
    token
}

fn base64_contains_colon(token: &[u8]) -> bool {
    if token.len() < 4 || token.len() % 4 == 1 {
        return false;
    }
    let mut accumulator = 0u32;
    let mut bits = 0;
    let mut padding = false;
    let mut colon = false;
    for &byte in token {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding = true;
                continue;
            }
            _ => return false,
        };
        if padding {
            return false;
        }
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            colon |= ((accumulator >> bits) & 0xff) == u32::from(b':');
            accumulator &= (1 << bits) - 1;
        }
    }
    colon
}

fn looks_opaque(token: &[u8]) -> bool {
    if token.len() < 8
        || (token.len() < 16 && !token.iter().any(u8::is_ascii_digit))
        || token.windows(3).any(|part| part == b"://")
        || token.starts_with(b"www.")
    {
        return false;
    }
    let mut frequencies = [0usize; 128];
    let (mut lower, mut upper, mut digits, mut symbols) = (0, 0, 0, 0);
    let mut hex = true;
    let mut base64 = true;
    let mut transitions = 0;
    let mut previous_group = 0;
    let mut distinct = 0;
    let mut maximum_frequency = 0;
    for &byte in token {
        let frequency = &mut frequencies[usize::from(byte)];
        distinct += usize::from(*frequency == 0);
        *frequency += 1;
        maximum_frequency = maximum_frequency.max(*frequency);
        lower += usize::from(byte.is_ascii_lowercase());
        upper += usize::from(byte.is_ascii_uppercase());
        digits += usize::from(byte.is_ascii_digit());
        symbols += usize::from(!byte.is_ascii_alphanumeric());
        hex &= byte.is_ascii_hexdigit();
        base64 &= byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'_' | b'-' | b'=');
        let group = if byte.is_ascii_alphabetic() {
            1
        } else if byte.is_ascii_digit() {
            2
        } else {
            0
        };
        transitions += usize::from(group != 0 && previous_group != 0 && group != previous_group);
        previous_group = group;
    }
    // A few hex prefix characters followed by megabytes of repeated prose are
    // not high-entropy content. Avoid classifying a string by length alone.
    if maximum_frequency > token.len() / 2 {
        return false;
    }
    if hex && token.len() >= 24 && lower + upper > 0 && distinct >= 6 {
        return true;
    }
    if base64
        && token.len() >= 32
        && distinct >= 10
        && ((lower > 0 && upper > 0) || (lower + upper > 0 && digits > 0) || token.ends_with(b"="))
    {
        return true;
    }
    if lower > 0 && upper > 0 && digits > 0 && symbols > 0 && distinct >= 6 {
        return true;
    }
    (token.len() >= 12 && lower >= 2 && upper >= 2 && digits > 0 && distinct >= 8)
        || (token.len() >= 10 && lower >= 2 && digits >= 2 && symbols > 0 && distinct >= 8)
        || (token.len() >= 12 && lower > 0 && digits > 0 && transitions >= 4 && distinct >= 9)
        || (token.len() >= 16 && lower >= 2 && upper >= 2 && symbols >= 2 && distinct >= 10)
}

#[cfg(test)]
mod tests {
    use super::is_sensitive;

    #[test]
    fn explicit_markers_hide_the_entire_entry_even_when_truncated() {
        for text in [
            "sk-",
            "sk-proj-",
            "sk-ant-test-example",
            "sk_live_example",
            "sk_test_example",
            "AIzaExample",
            "xoxb-example",
            "xoxp-example",
            "ghp_",
            "github_pat_example",
            "AKIA",
            "ASIAEXAMPLEACCESSKEY",
            "eyJ",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.example",
            "-----BEGIN PRIVATE KEY-----\nexample\n-----END PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "Bearer abc123",
            "Basic dXNlcjpwYXNz",
            "password=",
            "PASSWORD = hunter2",
            "{\"api_key\": \"example\"}",
            "client_secret = example",
            "DATABASE_PASSWORD=hunter2",
            "OPENAI_API_KEY=short-value",
            "AWS_SECRET_ACCESS_KEY=x",
            "AWS_ACCESS_KEY_ID=x",
            "DB_PASSWORD=x",
            "{\"clientSecret\": \"x\", \"apiKey\": \"y\"}",
            "databasePassword=x",
            "JSONToken=x",
            "tool --password hunter2",
            "--token example",
            "tool --api-key example",
            "--password↵ example",
            "Token:\nexample",
            "password↵ = example",
            "password\u{00a0}=\u{00a0}hunter2",
            "password\u{3000}=\u{3000}hunter2",
            "password\u{2003}=\u{202f}hunter2",
            "Bearer\u{00a0}abc123",
            "--password\u{3000}hunter2",
            "密码：例子",
            "密钥=示例",
            "令牌: example",
            "https://user:pass@example.com/path",
            "https://aZ8qmP2v9xQ7@example.com/repo",
            "https://exampletoken@example.com/repo",
            "https://example.com/?access_token=example",
            "https://example.com/?api_key=",
            "Please keep sk-proj-example out of the picker.",
            "A note\npassword = example\nwith more ordinary text.",
            "普通中文🔑sk-proj-example结束",
            "Notes ↵ secret: example ↵ end",
        ] {
            assert!(is_sensitive(text));
        }
    }

    #[test]
    fn opaque_passwords_and_encoded_values_are_hidden() {
        for text in [
            "P@ssw0rd!",
            "fA7!bC2?",
            "aZ8qmP2v9xQ7",
            "m8q4z2p9r7x3v6c5",
            "7e4a91d0c2b8f635a9d4e0c173b6f825",
            "QWxhZGRpbjpPcGVuU2VzYW1lV2l0aEV4YW1wbGU=",
            "A note containing `fA7!bC2?` in the middle.",
            "密码可能在中间fA7!bC2?这里结束。",
        ] {
            assert!(is_sensitive(text));
        }
    }

    #[test]
    fn ordinary_text_urls_and_dates_remain_visible() {
        for text in [
            "",
            "hello",
            "Hello, world!",
            "This is an ordinary sentence about password managers.",
            "Basic knowledge is useful.",
            "Bearer bonds are financial instruments.",
            "这是一段普通中文，包含数字 123。",
            "密码管理器很好用。",
            "你好👋，明天再见。",
            "2026-10-22",
            "2026-10-22T12:30:00Z",
            "1234567890123456789012345678901234567890",
            "https://example.com/normal/path?page=2&sort=ascending",
            "https://example.com:8443/",
            "https://example.com:8443/@ordinary-path",
            "https://example.com/SomeLongDocumentName2026.html",
            "www.example.com/about",
            "pneumonoultramicroscopicsilicovolcanoconiosis",
            "password reset instructions",
            "password\u{00a0}reset instructions",
            "The secret to this recipe is patience.",
            "api_key_example",
            "token_count = 12",
            "tokenCount = 12",
            "--token-count 12",
            "--password-reset instructions",
        ] {
            assert!(!is_sensitive(text));
        }
    }

    #[test]
    fn long_inputs_use_the_same_rules_without_length_only_redaction() {
        let mut repeated = String::from("00000000000000af");
        repeated.push_str(&"x".repeat(256 * 1024));
        assert!(!is_sensitive(&repeated));
        repeated.push_str("\napi_key=");
        assert!(is_sensitive(&repeated));

        let unicode = "普通中文与表情🙂 ".repeat(4096);
        assert!(!is_sensitive(&unicode));

        let layout = format!("password{}=hunter2", "\u{00a0}\u{3000}".repeat(4096));
        assert!(is_sensitive(&layout));
    }
}
