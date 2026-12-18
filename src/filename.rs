//! Choice of the name under which a download is saved.
//!
//! The name comes from the `Content-Disposition` header, else from the last segment of the URL
//! path, else defaults to `index.html`. The server controls both sources, so the name goes
//! through [`sanitize`]: it can neither leave the target directory nor be a name that Windows
//! refuses or treats as a device.

use percent_encoding::percent_decode_str;

/// Name used when neither the response nor the URL provides one, as wget does.
const FALLBACK: &str = "index.html";

/// Maximum length in bytes, well below the 255-byte limit of common file systems.
const MAX_LEN: usize = 200;

/// Safe file name for a response, from its `Content-Disposition` header and from the path of its
/// final URL, after redirects.
pub fn from_response(content_disposition: Option<&str>, url_path: &str) -> String {
    content_disposition
        .and_then(from_content_disposition)
        .and_then(|name| sanitize(&name))
        .or_else(|| from_url_path(url_path).and_then(|name| sanitize(&name)))
        .unwrap_or_else(|| FALLBACK.to_owned())
}

/// File name of a `Content-Disposition` value (RFC 6266).
///
/// The extended form `filename*` (RFC 8187), which declares its charset, wins over `filename`.
fn from_content_disposition(header: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for (name, value) in parameters(header) {
        if name.eq_ignore_ascii_case("filename*") {
            extended = extended.or_else(|| decode_extended(&value));
        } else if name.eq_ignore_ascii_case("filename") {
            plain = plain.or(Some(value));
        }
    }
    extended.or(plain)
}

/// The `name=value` parameters that follow the disposition type.
///
/// Values are tokens or quoted strings with backslash escapes; parameters without a value are
/// skipped.
fn parameters(header: &str) -> Vec<(String, String)> {
    let mut parameters = Vec::new();
    // The disposition type (`attachment`, `inline`) comes first and is not needed.
    let Some((_, mut rest)) = header.split_once(';') else {
        return parameters;
    };
    loop {
        rest = rest.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
        if rest.is_empty() {
            return parameters;
        }
        let name_end = rest.find(['=', ';']).unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_owned();
        rest = &rest[name_end..];
        let Some(value) = rest.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let (value, remainder) = match value.strip_prefix('"') {
            Some(quoted) => quoted_string(quoted),
            None => {
                let end = value.find(';').unwrap_or(value.len());
                (value[..end].trim().to_owned(), &value[end..])
            }
        };
        parameters.push((name, value));
        rest = remainder;
    }
}

/// Reads a quoted string whose opening quote is already consumed. Returns its unescaped content
/// and the input from the next `;` on.
fn quoted_string(input: &str) -> (String, &str) {
    let mut value = String::new();
    let mut chars = input.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '\\' => value.extend(chars.next().map(|(_, escaped)| escaped)),
            '"' => {
                let after = &input[index + 1..];
                let next = after.find(';').unwrap_or(after.len());
                return (value, &after[next..]);
            }
            _ => value.push(c),
        }
    }
    // Unterminated quote: keep what was read.
    (value, "")
}

/// Decodes an RFC 8187 value: `charset'language'percent-encoded-bytes`.
fn decode_extended(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    let bytes: Vec<u8> = percent_decode_str(parts.next()?).collect();
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(bytes).ok()
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        Some(bytes.into_iter().map(char::from).collect())
    } else {
        None
    }
}

/// Last segment of a URL path, percent-decoded; `None` when the path ends with `/`.
fn from_url_path(path: &str) -> Option<String> {
    let segment = path
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())?;
    Some(percent_decode_str(segment).decode_utf8_lossy().into_owned())
}

/// Turns an untrusted name into a bare file name that is safe to create, or `None` when nothing
/// usable remains.
///
/// - Only the last component is kept, whatever the separator: the server cannot choose the
///   directory, and `../../.bashrc` becomes `bashrc`.
/// - Leading dots are removed: no hidden file, no `..`.
/// - Control characters and the characters Windows forbids (`<>:"|?*`) become `_`.
/// - Trailing dots and spaces, which Windows silently drops, are removed.
/// - Windows device names (`CON`, `NUL`, `COM1`…) get a `_` prefix.
/// - The name is shortened to [`MAX_LEN`] bytes, keeping a short extension.
fn sanitize(name: &str) -> Option<String> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let replaced: String = last
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = replaced
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        return None;
    }
    let mut safe = shorten(trimmed, MAX_LEN);
    if is_windows_device(&safe) {
        safe.insert(0, '_');
    }
    Some(safe)
}

/// Shortens `name` to at most `max` bytes, on a character boundary, keeping its extension when it
/// is short.
fn shorten(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_owned();
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && extension.len() <= 16 => {
            (stem, Some(extension))
        }
        _ => (name, None),
    };
    let mut end = max - extension.map_or(0, |extension| extension.len() + 1);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    match extension {
        Some(extension) => format!("{}.{extension}", &stem[..end]),
        None => stem[..end].to_owned(),
    }
}

/// Whether Windows treats the name as a device, whatever its extension: `nul.txt` is one too.
fn is_windows_device(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    match stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    {
        Some(number) => matches!(
            number,
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        ),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disposition(header: &str) -> Option<String> {
        from_content_disposition(header)
    }

    #[test]
    fn content_disposition_tokens_and_quoted_strings() {
        assert_eq!(
            disposition("attachment; filename=report.pdf").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            disposition(r#"attachment; filename="my report.pdf""#).as_deref(),
            Some("my report.pdf")
        );
        assert_eq!(
            disposition(r#"attachment; filename="a\"b.txt""#).as_deref(),
            Some("a\"b.txt")
        );
        assert_eq!(
            disposition(r#"inline; FILENAME="x.bin"; size=3"#).as_deref(),
            Some("x.bin")
        );
        assert_eq!(
            disposition(r#"attachment; filename="semi;colon.txt""#).as_deref(),
            Some("semi;colon.txt")
        );
    }

    #[test]
    fn content_disposition_extended_form_wins() {
        let header = r#"attachment; filename="plain.txt"; filename*=UTF-8''na%C3%AFve%20file.txt"#;
        assert_eq!(disposition(header).as_deref(), Some("naïve file.txt"));
        let latin1 = "attachment; filename*=iso-8859-1'fr'caf%E9.txt";
        assert_eq!(disposition(latin1).as_deref(), Some("café.txt"));
        let unknown_charset = r#"attachment; filename*=koi8-r''x; filename="y.txt""#;
        assert_eq!(disposition(unknown_charset).as_deref(), Some("y.txt"));
    }

    #[test]
    fn content_disposition_without_file_name() {
        assert_eq!(disposition("attachment"), None);
        assert_eq!(disposition("attachment; size=12"), None);
        assert_eq!(disposition("attachment; filename"), None);
    }

    #[test]
    fn url_path_last_segment() {
        assert_eq!(
            from_url_path("/files/archive.tar.gz").as_deref(),
            Some("archive.tar.gz")
        );
        assert_eq!(from_url_path("/a/b%20c.txt").as_deref(), Some("b c.txt"));
        assert_eq!(from_url_path("/dir/"), None);
        assert_eq!(from_url_path("/"), None);
        assert_eq!(from_url_path(""), None);
    }

    #[test]
    fn sanitize_keeps_a_bare_name() {
        assert_eq!(sanitize("../../.bashrc").as_deref(), Some("bashrc"));
        assert_eq!(
            sanitize(r"..\..\Windows\evil.dll").as_deref(),
            Some("evil.dll")
        );
        assert_eq!(sanitize("/etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(
            sanitize("a<b>c:d\"e|f?g*h.txt").as_deref(),
            Some("a_b_c_d_e_f_g_h.txt")
        );
        assert_eq!(sanitize("tab\there.txt").as_deref(), Some("tab_here.txt"));
        assert_eq!(sanitize("name. . ").as_deref(), Some("name"));
        assert_eq!(sanitize(".."), None);
        assert_eq!(sanitize("dir/"), None);
        assert_eq!(sanitize("   "), None);
    }

    #[test]
    fn sanitize_defuses_windows_devices() {
        assert_eq!(sanitize("NUL").as_deref(), Some("_NUL"));
        assert_eq!(sanitize("con.txt").as_deref(), Some("_con.txt"));
        assert_eq!(sanitize("com1.log").as_deref(), Some("_com1.log"));
        assert_eq!(sanitize("lpt¹").as_deref(), Some("_lpt¹"));
        assert_eq!(sanitize("console.log").as_deref(), Some("console.log"));
        assert_eq!(sanitize("com10").as_deref(), Some("com10"));
    }

    #[test]
    fn sanitize_shortens_long_names_on_char_boundaries() {
        let long = format!("{}.tar.gz", "é".repeat(150));
        let short = sanitize(&long).unwrap();
        assert!(short.len() <= MAX_LEN, "{} bytes", short.len());
        assert!(short.ends_with("é.gz"), "{short}");
    }

    #[test]
    fn from_response_order_of_preference() {
        assert_eq!(
            from_response(Some(r#"attachment; filename="r.pdf""#), "/dl"),
            "r.pdf"
        );
        assert_eq!(from_response(Some("attachment"), "/files/a.zip"), "a.zip");
        assert_eq!(
            from_response(Some(r#"attachment; filename="..""#), "/files/a.zip"),
            "a.zip"
        );
        assert_eq!(from_response(None, "/"), "index.html");
    }
}
