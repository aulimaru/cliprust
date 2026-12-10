//! Heuristics for identifying credentials in clipboard text.

use std::io::{self, Read};

pub const REDACTED_PREVIEW: &str = "[sensitive content]";
// Increment whenever detection or preview sanitization rules change. Persisted
// previews with an older policy must be checked before their cached status is used.
pub const POLICY_VERSION: u32 = 3;

// Use the same sniff window on an open file and on clipboard input. A prefix
// can rule out binary data, but only the complete text can qualify for purge.
pub const SNIFF_BYTES: usize = 8192;

pub fn may_be_text(prefix: &[u8]) -> bool {
    !prefix.contains(&0)
        && !std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some())
        && infer::get(prefix).is_none_or(is_text_format)
}

pub fn is_text_format(kind: infer::Type) -> bool {
    kind.matcher_type() == infer::MatcherType::Text
        || matches!(kind.extension(), "pem" | "ps" | "rtf")
}

pub fn sensitive_text(bytes: &[u8]) -> Option<&str> {
    if !may_be_text(&bytes[..bytes.len().min(SNIFF_BYTES)]) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.contains('\0') && !is_length_summary(text) && is_sensitive(text)).then_some(text)
}

pub fn length_summary(bytes: u64, characters: Option<u64>) -> String {
    match characters {
        Some(count) => format!("{REDACTED_PREVIEW} ({bytes} bytes, {count} characters)"),
        None => format!("{REDACTED_PREVIEW} ({bytes} bytes)"),
    }
}

pub fn count_marked(reader: &mut impl Read) -> io::Result<Option<String>> {
    let mut buffer = [0; 8192];
    let mut pending = 0;
    let mut bytes = 0u64;
    let mut characters = Some(0u64);
    loop {
        let read = match reader.read(&mut buffer[pending..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Never print reader diagnostics or treat an input error as an output broken pipe.
            Err(_) => return Err(io::Error::other("failed to read marked clipboard input")),
        };
        bytes = bytes
            .checked_add(read as u64)
            .ok_or_else(|| io::Error::other("marked clipboard byte count overflow"))?;
        let Some(count) = &mut characters else {
            continue;
        };
        let end = pending + read;
        let valid = match std::str::from_utf8(&buffer[..end]) {
            Ok(text) => text,
            Err(e) if e.error_len().is_none() => {
                std::str::from_utf8(&buffer[..e.valid_up_to()]).expect("validated UTF-8 prefix")
            }
            Err(_) => {
                characters = None;
                pending = 0;
                continue;
            }
        };
        // Each scalar consumes at least one of the bytes already counted.
        *count += valid.chars().count() as u64;
        let valid_end = valid.len();
        pending = end - valid_end;
        // Carry at most three bytes of an unfinished scalar into the next read.
        buffer.copy_within(valid_end..end, 0);
    }
    if pending != 0 {
        characters = None;
    }
    Ok((bytes != 0).then(|| length_summary(bytes, characters)))
}

pub fn is_length_summary(text: &str) -> bool {
    fn count(field: &str) -> Option<u64> {
        if field.starts_with('0') || !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        field.parse().ok()
    }
    let Some(fields) = text
        .strip_prefix(REDACTED_PREVIEW)
        .and_then(|rest| rest.strip_prefix(" ("))
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    if let Some(bytes) = fields.strip_suffix(" bytes") {
        return count(bytes).is_some();
    }
    let Some((bytes, chars)) = fields
        .strip_suffix(" characters")
        .and_then(|rest| rest.split_once(" bytes, "))
    else {
        return false;
    };
    matches!((count(bytes), count(chars)), (Some(b), Some(c)) if c <= b && b <= c.saturating_mul(4))
}

/// Whether the entire entry's preview should be hidden.
///
/// Explicit credential markers include truncated prefixes, since an old
/// database may contain only a partial preview. Unlabelled passwords and opaque
/// strings use heuristics: hashes/identifiers can be false positives, while weak
/// passwords and natural-language passphrases can be missed.
pub fn is_sensitive(text: &str) -> bool {
    classify(text, false)
}

// Old caches may end in the middle of an AWS identifier. Once hidden, the
// cached placeholder remains protected independently of future policy changes.
pub fn is_sensitive_cache(text: &str) -> bool {
    text == REDACTED_PREVIEW || classify(text, true)
}

fn classify(text: &str, legacy: bool) -> bool {
    let bytes = text.as_bytes();
    if has_credential_marker(bytes, legacy) {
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
        let token = trim_token(&bytes[start..end]);
        if (legacy || !is_titlecase_word(token)) && looks_opaque(token) {
            return true;
        }
        start = end;
    }
    false
}

fn has_credential_marker(bytes: &[u8], legacy: bool) -> bool {
    let mut authority_start = None;
    let mut in_query = false;
    let mut auth_path = false;
    for (index, &byte) in bytes.iter().enumerate() {
        let rest = &bytes[index..];
        if byte.is_ascii_whitespace() || matches!(byte, b'\'' | b'"' | b'<' | b'>') {
            authority_start = None;
            in_query = false;
        } else if byte == b':' && rest.starts_with(b"://") {
            if url_has_credentials(&rest[3..]) {
                return true;
            }
            authority_start = Some(index + 3);
            in_query = false;
        } else if byte.eq_ignore_ascii_case(&b'w') && starts_ignore_case(rest, b"www.") {
            authority_start = Some(index);
            in_query = false;
        } else if let Some(start) = authority_start {
            if matches!(byte, b'?' | b'#') || (in_query && byte == b'&') {
                if !in_query {
                    auth_path = bytes[start..index]
                        .split(|&b| b == b'/')
                        .skip(1)
                        .any(|segment| {
                            [
                                b"callback".as_slice(),
                                b"oauth",
                                b"oauth2",
                                b"authorize",
                                b"signin-oidc",
                            ]
                            .iter()
                            .any(|name| segment.eq_ignore_ascii_case(name))
                        });
                }
                in_query = true;
                if is_credential_parameter(&rest[1..], auth_path) {
                    return true;
                }
            }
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
                b"glpat-".as_slice(),
                b"ghp_",
                b"gho_",
                b"ghu_",
                b"ghs_",
                b"ghr_",
                b"github_pat_",
            ]
            .iter()
            .any(|prefix| rest.starts_with(prefix)),
            b'A' => {
                rest.starts_with(b"AKIA")
                    || rest.starts_with(b"AIza")
                    || rest.strip_prefix(b"ASIA").is_some_and(|suffix| {
                        legacy
                            || suffix.get(..16).is_some_and(|id| {
                                id.iter()
                                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                                    && !suffix.get(16).is_some_and(u8::is_ascii_alphanumeric)
                            })
                    })
            }
            b'x' => [b"xoxb-", b"xoxp-", b"xoxa-", b"xoxr-", b"xoxs-"]
                .iter()
                .any(|p| rest.starts_with(*p)),
            b'r' => rest.starts_with(b"rk_live_") || rest.starts_with(b"rk_test_"),
            b'w' => rest.starts_with(b"whsec_"),
            b'y' => rest.starts_with(b"ya29."),
            b'n' => has_alphanumeric_body(rest, b"npm_", 36),
            b'h' => has_alphanumeric_body(rest, b"hf_", 30),
            b'p' => has_token_body(rest, b"pypi-Ag", 16),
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
                        && (legacy || !is_titlecase_word(token))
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

fn is_titlecase_word(token: &[u8]) -> bool {
    token.first().is_some_and(u8::is_ascii_uppercase)
        && token[1..].iter().all(u8::is_ascii_lowercase)
}

fn has_token_body(bytes: &[u8], prefix: &[u8], minimum: usize) -> bool {
    bytes
        .strip_prefix(prefix)
        .and_then(|rest| rest.get(..minimum))
        .is_some_and(|body| {
            body.iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
        })
}

fn has_alphanumeric_body(bytes: &[u8], prefix: &[u8], minimum: usize) -> bool {
    bytes
        .strip_prefix(prefix)
        .and_then(|rest| rest.get(..minimum))
        .is_some_and(|body| body.iter().all(u8::is_ascii_alphanumeric))
}

fn is_credential_parameter(field: &[u8], auth_path: bool) -> bool {
    // These names are also used for country codes and dictionary lookups.
    for name in [b"key=".as_slice(), b"code="] {
        if starts_ignore_case(field, name) {
            let value = field[name.len()..]
                .split(|&b| {
                    !b.is_ascii_graphic() || matches!(b, b'&' | b'#' | b'\'' | b'"' | b'<' | b'>')
                })
                .next()
                .unwrap_or_default();
            return auth_path || looks_opaque(value);
        }
    }
    const NAMES: &[&[u8]] = &[
        b"sig=",
        b"signature=",
        b"auth=",
        b"authkey=",
        b"jwt=",
        b"credential=",
        b"x-amz-credential=",
        b"x-amz-signature=",
        b"x-amz-security-token=",
        b"x-goog-signature=",
        b"x-goog-credential=",
        b"awsaccesskeyid=",
        b"oauth_token=",
        b"sessionid=",
        b"session=",
        b"session_id=",
        b"session_key=",
        b"session_token=",
    ];
    NAMES.iter().any(|name| starts_ignore_case(field, name))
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
    for host in [b"discord.com".as_slice(), b"discordapp.com"] {
        if starts_ignore_case(authority, host) {
            if let Some(path) = authority[host.len()..].strip_prefix(b"/api/webhooks/") {
                let digits = path.iter().take_while(|b| b.is_ascii_digit()).count();
                if digits > 0 && has_token_body(&path[digits..], b"/", 8) {
                    return true;
                }
            }
        }
    }
    let host = b"hooks.slack.com";
    if starts_ignore_case(authority, host) {
        if let Some(path) = authority[host.len()..].strip_prefix(b"/services/") {
            let mut parts = path.splitn(3, |&b| b == b'/');
            if matches!((parts.next(), parts.next(), parts.next()), (Some(team), Some(app), Some(key))
                if team.starts_with(b"T") && team.iter().all(u8::is_ascii_alphanumeric)
                && app.starts_with(b"B") && app.iter().all(u8::is_ascii_alphanumeric)
                && has_token_body(key, b"", 8))
            {
                return true;
            }
        }
    }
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
            "https://files.example.invalid/report?download=1&X-Amz-Signature=demo",
            "https://files.example.invalid/report?sig=demo",
            "www.example.invalid/report?view=table&session=demo",
            "https://example.invalid/callback?code=demo",
            "https://example.invalid/#sessionid=demo",
            "https://hooks.slack.com/services/TEXAMPLE/BEXAMPLE/syntheticvalue",
            "https://discord.com/api/webhooks/123456789/syntheticvalue",
            "glpat-synthetic",
            "rk_test_synthetic",
            "xoxr-synthetic",
            "whsec_synthetic",
            "ya29.synthetic",
            "npm_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "hf_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "pypi-Agaaaaaaaaaaaaaaaa",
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
            "Bearer Bonds",
            "Pneumonoultramicroscopicsilicovolcanoconiosis",
            "Travel through ASIA and the ASIAN continent",
            "https://example.invalid/ASIA?region=ASIA&signature_style=short",
            "https://example.invalid/help?sort=key&monkey=banana",
            "https://example.invalid/countries?code=DE",
            "https://example.invalid/dictionary?key=apple",
            "https://discord.com/api/webhooks/help",
            "https://example.invalid/docs/pypi-guide",
            "https://example.invalid/docs/pypi-package-documentation",
            "https://example.invalid/docs/npm_config_package_lock_only_for_local_testing",
            "npm_config_registry",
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
    fn full_text_detection_includes_text_formats_and_skips_binary_containers() {
        use super::sensitive_text;
        for text in [
            "-----BEGIN PRIVATE KEY-----\nsynthetic\n-----END PRIVATE KEY-----",
            "#!/bin/sh\npassword=synthetic",
            "<html><body>password=synthetic</body></html>",
        ] {
            assert_eq!(sensitive_text(text.as_bytes()), Some(text));
        }
        assert!(sensitive_text(b"%PDF-1.4\n% password=synthetic\n%%EOF").is_none());
    }

    #[test]
    fn summaries_accept_only_canonical_nonempty_counts() {
        use super::is_length_summary;
        assert!(is_length_summary("[sensitive content] (42 bytes)"));
        assert!(is_length_summary(
            "[sensitive content] (42 bytes, 37 characters)"
        ));
        for fields in [
            "0 bytes",
            "01 bytes",
            "+1 bytes",
            "３ bytes",
            "1 bytes) extra",
            "18446744073709551616 bytes",
            "42 bytes, 37 characters) password=demo",
            "+42 bytes, 37 characters",
            "042 bytes, 37 characters",
            "42 bytes, 037 characters",
            "42 bytes, ３７ characters",
            "42 bytes, 43 characters",
            "5 bytes, 1 characters",
            "0 bytes, 0 characters",
            "18446744073709551616 bytes, 37 characters",
        ] {
            assert!(!is_length_summary(&format!(
                "[sensitive content] ({fields})"
            )));
        }
    }

    #[test]
    fn marked_counts_survive_split_scalars_interruptions_and_invalid_utf8() {
        use super::count_marked;
        use std::io::{self, Read};

        // Interrupt every one-byte read, including the read at EOF.
        struct Bytewise<'a> {
            remaining: &'a [u8],
            interrupt: bool,
            fail_at_eof: bool,
        }
        impl Read for Bytewise<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                match self.remaining.split_first() {
                    Some((&byte, rest)) => {
                        buf[0] = byte;
                        self.remaining = rest;
                        Ok(1)
                    }
                    None if self.fail_at_eof => Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "synthetic payload",
                    )),
                    None => Ok(0),
                }
            }
        }
        let inputs = [
            ("\0é文🙂e\u{301}\n".as_bytes(), "14 bytes, 7 characters"),
            (b" \t\n".as_slice(), "3 bytes, 3 characters"),
            (b"\xf0\x9f\x99", "3 bytes"),
            (b"\xe0\x80\x80rest", "7 bytes"),
            (b"\xed\xa0\x80", "3 bytes"),
        ];
        for (payload, expected) in inputs {
            let mut reader = Bytewise {
                remaining: payload,
                interrupt: false,
                fail_at_eof: false,
            };
            assert_eq!(
                count_marked(&mut reader).unwrap().unwrap(),
                format!("[sensitive content] ({expected})")
            );
            reader.remaining = payload;
            reader.fail_at_eof = true;
            let error = count_marked(&mut reader).unwrap_err();
            assert_ne!(error.kind(), io::ErrorKind::BrokenPipe);
            assert!(!error.to_string().contains("synthetic payload"));
        }
        assert!(count_marked(&mut b"".as_slice()).unwrap().is_none());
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
