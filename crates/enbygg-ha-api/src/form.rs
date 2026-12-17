//! Form bodies in either encoding. HA's token endpoint takes `application/x-www-form-urlencoded`
//! and `multipart/form-data` (the frontend sends a browser `FormData`).

use std::collections::HashMap;

/// Parse a form body according to its `Content-Type`. Unknown types are tried as URL-encoded.
pub fn parse(content_type: Option<&str>, body: &[u8]) -> HashMap<String, String> {
    if let Some(boundary) = content_type.and_then(multipart_boundary) {
        return parse_multipart(&boundary, body);
    }
    parse_urlencoded(&String::from_utf8_lossy(body))
}

fn multipart_boundary(content_type: &str) -> Option<String> {
    let (kind, params) = content_type.split_once(';')?;
    if !kind.trim().eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    params.split(';').find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        k.eq_ignore_ascii_case("boundary")
            .then(|| v.trim_matches('"').to_string())
    })
}

fn parse_urlencoded(s: &str) -> HashMap<String, String> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Text fields of a `multipart/form-data` body; files are not needed here and are skipped.
fn parse_multipart(boundary: &str, body: &[u8]) -> HashMap<String, String> {
    let text = String::from_utf8_lossy(body);
    let delimiter = format!("--{boundary}");
    let mut fields = HashMap::new();
    for part in text.split(delimiter.as_str()).skip(1) {
        if part.starts_with("--") {
            break;
        }
        let part = part.strip_prefix("\r\n").unwrap_or(part);
        let Some((headers, value)) = part.split_once("\r\n\r\n") else {
            continue;
        };
        let disposition = headers
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("content-disposition:"));
        let name = disposition.and_then(|d| {
            d.split(';').find_map(|p| {
                let (k, v) = p.trim().split_once('=')?;
                (k == "name").then(|| v.trim_matches('"').to_string())
            })
        });
        let is_file = disposition.is_some_and(|d| d.contains("filename="));
        if let (Some(name), false) = (name, is_file) {
            let value = value.strip_suffix("\r\n").unwrap_or(value);
            fields.insert(name, value.to_string());
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlencoded() {
        let f = parse(
            Some("application/x-www-form-urlencoded"),
            b"grant_type=authorization_code&client_id=http%3A%2F%2Fha%2F&x=a+b&bad=%zz&end=%4",
        );
        assert_eq!(f["grant_type"], "authorization_code");
        assert_eq!(f["client_id"], "http://ha/");
        assert_eq!(f["x"], "a b");
        assert_eq!(f["bad"], "%zz");
        assert_eq!(f["end"], "%4");
    }

    #[test]
    fn multipart() {
        let body = "------b\r\nContent-Disposition: form-data; name=\"client_id\"\r\n\r\nhttp://ha/\r\n\
                    ------b\r\nContent-Disposition: form-data; name=\"code\"\r\n\r\nabc\r\n\
                    ------b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"x.txt\"\r\n\r\nfile\r\n\
                    ------b--\r\n";
        let f = parse(Some("multipart/form-data; boundary=----b"), body.as_bytes());
        assert_eq!(f["client_id"], "http://ha/");
        assert_eq!(f["code"], "abc");
        assert!(!f.contains_key("f"));
    }
}
