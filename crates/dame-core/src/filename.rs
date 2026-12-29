use percent_encoding::percent_decode_str;
use reqwest::Url;

const MAX_BYTES: usize = 200;

/// Turn an untrusted name into a single safe path component on every platform.
pub(crate) fn sanitize(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !is_invisible(*c))
        .map(|c| if r#"<>:"|?*"#.contains(c) { '_' } else { c })
        .collect();
    // Leading dots would hide the file; Windows drops trailing dots and spaces.
    let name = cleaned
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' ']);
    if name.is_empty() {
        return None;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let name = if is_reserved(stem) {
        format!("_{name}")
    } else {
        name.to_string()
    };
    Some(truncate(&name))
}

/// Control characters, and the ones that can disguise an extension.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

fn is_reserved(stem: &str) -> bool {
    let s = stem.to_ascii_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&s.as_str()) {
        return true;
    }
    let mut digits = match s.strip_prefix("COM").or_else(|| s.strip_prefix("LPT")) {
        Some(rest) => rest.chars(),
        None => return false,
    };
    matches!(
        (digits.next(), digits.next()),
        (Some('1'..='9' | '¹' | '²' | '³'), None)
    )
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 20 => {
            // Keep `.tar.gz` and the like together.
            let stem = &name[..i];
            let i = stem.strip_suffix(".tar").map_or(i, str::len);
            name.split_at(if i == 0 { stem.len() } else { i })
        }
        _ => (name, ""),
    }
}

fn truncate(name: &str) -> String {
    if name.len() <= MAX_BYTES {
        return name.into();
    }
    let (stem, ext) = split_ext(name);
    let mut end = MAX_BYTES - ext.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", &stem[..end])
}

/// `report.pdf` becomes `report (1).pdf`.
pub(crate) fn numbered(name: &str, n: u32) -> String {
    let (stem, ext) = split_ext(name);
    format!("{stem} ({n}){ext}")
}

pub(crate) fn from_url(url: &Url) -> Option<String> {
    let last = url.path_segments()?.rfind(|s| !s.is_empty())?;
    sanitize(&percent_decode_str(last).decode_utf8_lossy())
}

pub(crate) fn from_content_disposition(value: &[u8]) -> Option<String> {
    let value = String::from_utf8_lossy(value);
    let mut plain = None;
    for (key, val) in params(&value) {
        if key == "filename*" {
            // charset'language'percent-encoded
            let mut parts = val.splitn(3, '\'');
            let charset = parts.next()?.to_ascii_lowercase();
            if let (Some(_), Some(enc)) = (parts.next(), parts.next()) {
                let bytes: Vec<u8> = percent_decode_str(enc).collect();
                let text = match charset.as_str() {
                    "iso-8859-1" => bytes.iter().map(|b| *b as char).collect(),
                    _ => String::from_utf8_lossy(&bytes).into_owned(),
                };
                if let Some(name) = sanitize(&text) {
                    return Some(name);
                }
            }
        } else if key == "filename" && plain.is_none() {
            plain = sanitize(&val);
        }
    }
    plain
}

/// Split header parameters, respecting quoted strings.
fn params(header: &str) -> Vec<(String, String)> {
    let mut pieces = vec![String::new()];
    let (mut quoted, mut escaped) = (false, false);
    for c in header.chars() {
        let cur = pieces.last_mut().unwrap();
        if escaped {
            cur.push(c);
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if c == ';' && !quoted {
            pieces.push(String::new());
        } else {
            cur.push(c);
        }
    }
    pieces
        .iter()
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_names_become_single_components() {
        for (raw, want) in [
            ("../../etc/passwd", Some("passwd")),
            (r"..\..\evil.exe", Some("evil.exe")),
            ("a:b?.txt", Some("a_b_.txt")),
            (".bashrc", Some("bashrc")),
            ("trail. . ", Some("trail")),
            ("con.txt", Some("_con.txt")),
            ("COM1", Some("_COM1")),
            ("COM10", Some("COM10")),
            ("photo\u{202e}gpj.exe", Some("photogpj.exe")),
            ("a\0b\n.zip", Some("ab.zip")),
            ("..", None),
            ("", None),
            ("dir/", None),
        ] {
            assert_eq!(sanitize(raw).as_deref(), want, "{raw:?}");
        }
    }

    #[test]
    fn long_names_keep_their_extension() {
        let name = sanitize(&format!("{}.tar", "é".repeat(300))).unwrap();
        assert!(name.len() <= MAX_BYTES && name.ends_with(".tar"));
    }

    #[test]
    fn content_disposition() {
        for (raw, want) in [
            (
                r#"attachment; filename="a;b \"c\".txt""#,
                Some("a;b _c_.txt"),
            ),
            ("attachment; filename=plain.bin", Some("plain.bin")),
            (
                "attachment; filename=x.txt; filename*=UTF-8''na%C3%AFve.txt",
                Some("naïve.txt"),
            ),
            ("attachment; filename*=UTF-8''..%2F..%2Fx.sh", Some("x.sh")),
            ("inline", None),
        ] {
            assert_eq!(
                from_content_disposition(raw.as_bytes()).as_deref(),
                want,
                "{raw}"
            );
        }
    }

    #[test]
    fn numbering_and_urls() {
        assert_eq!(numbered("report.pdf", 1), "report (1).pdf");
        assert_eq!(numbered("README", 2), "README (2)");
        assert_eq!(numbered("src.tar.xz", 1), "src (1).tar.xz");
        assert_eq!(numbered("src.tar", 1), "src (1).tar");
        let url = |s| Url::parse(s).unwrap();
        assert_eq!(
            from_url(&url("https://h/a%20b.zip?t=1")).as_deref(),
            Some("a b.zip")
        );
        assert_eq!(from_url(&url("https://h/")), None);
    }
}
