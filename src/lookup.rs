//! LRCLIB v1 matching. The caller supplies transport, timeouts and throttling.
use crate::lrc::{self, Line};
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Network,
    RateLimited,
    InvalidData,
    NotFound,
    Unsynced,
    Instrumental,
}

// These fields are shared by LRCLIB, the AMLL compatibility API and LrcAPI.
#[derive(Deserialize)]
pub(crate) struct Record {
    #[serde(alias = "trackName")]
    pub title: String,
    #[serde(alias = "artistName")]
    pub artist: String,
    #[serde(alias = "albumName")]
    pub album: Option<String>,
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(alias = "syncedLyrics", alias = "lyrics")]
    pub lrc: Option<String>,
}

impl Record {
    pub fn runtime(&self) -> Option<i64> {
        self.duration
            .filter(|s| (0.001..86_400.).contains(s))
            .map(|s| (s * 1000.).round() as i64)
    }
}

pub(crate) fn records(body: &[u8]) -> Result<Vec<Record>, Error> {
    // Direct deserialization skips artwork, plain lyrics and other large
    // fields. Recover valid alternatives when a single row is malformed.
    if let Ok(rows) = serde_json::from_slice::<Vec<Record>>(body) {
        return Ok(rows);
    }
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(body).map_err(|_| Error::InvalidData)?;
    Ok(rows
        .into_iter()
        .take(40)
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

pub(crate) fn encode(input: &str) -> String {
    use std::fmt::Write;
    let mut value = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            value.push(b as char);
        } else {
            write!(value, "%{b:02X}").unwrap();
        }
    }
    value
}

// Ignore differences in spacing, punctuation and case, but preserve version
// labels (live, remix, radio edit, etc.) and non-Latin characters.
// Windows provides a built-in Traditional to Simplified mapping. It only
// affects comparisons. Never rewrite the words drawn in the overlay.
#[cfg(windows)]
pub(crate) fn simplified(s: &str) -> Option<String> {
    use windows_sys::{
        core::w,
        Win32::Globalization::{LCMapStringEx, LCMAP_SIMPLIFIED_CHINESE},
    };
    if !s.chars().any(|c| ('一'..='鿿').contains(&c)) {
        return None;
    }
    let input: Vec<u16> = s.encode_utf16().collect();
    let mut output = vec![0u16; input.len() * 2 + 8];
    // The input and output buffers are distinct. Counts are in UTF-16 units.
    let n = unsafe {
        LCMapStringEx(
            w!("zh-CN"),
            LCMAP_SIMPLIFIED_CHINESE,
            input.as_ptr(),
            input.len() as i32,
            output.as_mut_ptr(),
            output.len() as i32,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if n <= 0 {
        return None;
    }
    let text = String::from_utf16(&output[..n as usize]).ok()?;
    (text != s).then_some(text)
}
#[cfg(not(windows))]
pub(crate) fn simplified(_: &str) -> Option<String> {
    None
}

pub(crate) fn key(s: &str) -> String {
    let normalized = (!s.is_ascii()).then(|| s.nfkc().collect::<String>());
    let mapped = normalized.as_deref().and_then(simplified);
    let s = mapped.as_deref().or(normalized.as_deref()).unwrap_or(s);
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || matches!(c, '+' | '&') {
            if space && !out.is_empty() {
                out.push(' ');
            }
            out.push(c);
            space = false;
        } else if c != '\'' && c != '’' {
            space = true;
        }
    }
    if out.is_empty() {
        s.trim().to_lowercase()
    } else {
        out
    }
}

pub(crate) fn credits<'a>(title: &'a str, artist: &'a str) -> (&'a str, &'a str, String) {
    let mut title_base = title;
    let mut guest = String::new();
    // Only remove an explicit terminal feature credit, never a version suffix.
    if let Some(i) = title.rfind(['(', '[']) {
        let end = if title.as_bytes()[i] == b'(' {
            ')'
        } else {
            ']'
        };
        if let Some(parts) = title[i + 1..].strip_suffix(end) {
            let parts = parts.to_ascii_lowercase();
            for prefix in ["feat. ", "feat ", "ft. ", "ft ", "featuring "] {
                if let Some(feature) = parts.strip_prefix(prefix) {
                    guest = key(feature);
                    title_base = title[..i].trim_end();
                    break;
                }
            }
        }
    }
    if !artist.contains([' ', ';']) {
        return (title_base, artist, guest);
    }
    let artist_lower = artist.to_ascii_lowercase();
    for sep in [
        " feat. ",
        " ft. ",
        " feat ",
        " ft ",
        " featuring ",
        ";",
        ", ",
    ] {
        if let Some(i) = artist_lower.find(sep) {
            if guest.is_empty() {
                guest = key(&artist[i + sep.len()..]);
            }
            return (title_base, artist[..i].trim_end(), guest);
        }
    }
    (title_base, artist, guest)
}

fn matching(
    records: Vec<Record>,
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: i64,
) -> Result<Vec<Line>, Error> {
    let (base, primary, guest) = credits(title, artist);
    if base.is_empty() || primary.is_empty() {
        return Err(Error::NotFound);
    }
    let (base, primary, album) = (key(base), key(primary), key(album));
    let mut matches = Vec::new();
    for r in records.into_iter().take(40) {
        let Some(runtime) = r.runtime() else { continue };
        let delta = runtime.abs_diff(duration_ms);
        if duration_ms > 0 && delta > 2000 {
            continue;
        }
        let (other_base, other_primary, other_guest) = credits(&r.title, &r.artist);
        if key(other_base) != base
            || key(other_primary) != primary
            || (!guest.is_empty() && !other_guest.is_empty() && guest != other_guest)
        {
            continue;
        }
        let full = (guest.is_empty() && other_guest.is_empty())
            || (key(artist) == key(&r.artist) && key(title) == key(&r.title));
        let same_album = !album.is_empty() && r.album.as_deref().is_some_and(|a| key(a) == album);
        if duration_ms <= 0 && ((!album.is_empty() && !same_album) || !full) {
            continue;
        }
        matches.push((
            (!same_album, !full, if duration_ms > 0 { delta } else { 0 }),
            runtime,
            r,
        ));
    }
    matches.sort_by_key(|(rank, _, _)| *rank);
    if duration_ms <= 0 {
        // Comparing only to the first result misses ambiguity if it sits
        // between two cuts whose durations differ by more than two seconds.
        let mut lengths = matches.iter().map(|(_, ms, _)| *ms);
        if let Some(first) = lengths.next() {
            let (min, max) = lengths.fold((first, first), |(lo, hi), ms| (lo.min(ms), hi.max(ms)));
            if max - min > 2000 {
                return Err(Error::NotFound);
            }
        }
    }
    let mut reason = Error::NotFound;
    for (_, runtime, r) in matches {
        if r.instrumental {
            if reason == Error::NotFound {
                reason = Error::Instrumental;
            }
            continue;
        }
        reason = Error::Unsynced;
        let Some(text) = r
            .lrc
            .filter(|x| !x.trim().is_empty() && x.len() <= 2 * 1024 * 1024)
        else {
            continue;
        };
        let lines = lrc::parse(&text);
        let mut content = lines.iter().filter(|line| !line.text.is_empty());
        // A placeholder or broken first match must not hide a later timed version.
        if let (Some(first), Some(last)) = (content.next(), content.next_back()) {
            if first.at_ms >= -3000 && last.at_ms > 0 && last.at_ms <= runtime + 3000 {
                return Ok(lines);
            }
        }
    }
    Err(reason)
}

pub fn find(
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: i64,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, Error>,
) -> Result<Vec<Line>, Error> {
    let (title, artist, album) = (title.trim(), artist.trim(), album.trim());
    if title.is_empty() || artist.is_empty() {
        return Err(Error::NotFound);
    }
    let params = |t: &str, a: &str| format!("track_name={}&artist_name={}", encode(t), encode(a));
    let full = params(title, artist);
    let mut requests = Vec::new();
    if !album.is_empty() && (1..=3_600_000).contains(&duration_ms) {
        let secs = ((duration_ms + 500) / 1000).max(1);
        requests.push(format!(
            "/api/get?{full}&album_name={}&duration={secs}",
            encode(album)
        ));
    }
    requests.push(format!("/api/search?{full}"));
    let (base, primary, _) = credits(title, artist);
    if (base, primary) != (title, artist) && !base.is_empty() && !primary.is_empty() {
        requests.push(format!("/api/search?{}", params(base, primary)));
    }
    let mut reason = Error::NotFound;
    for path in requests {
        let bytes = match get(&path) {
            Ok(body) => body,
            Err(Error::NotFound) => continue,
            Err(other) => return Err(other),
        };
        let records = if path.starts_with("/api/get?") {
            vec![serde_json::from_slice(&bytes).map_err(|_| Error::InvalidData)?]
        } else {
            records(&bytes)?
        };
        drop(bytes);
        match matching(records, title, artist, album, duration_ms) {
            Ok(lines) => return Ok(lines),
            Err(Error::NotFound) => (),
            Err(Error::Instrumental) => return Err(Error::Instrumental),
            Err(err) => reason = err,
        }
    }
    Err(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record() -> serde_json::Value {
        json!({"artistName":"A","trackName":"T","albumName":"Album","duration":120,
            "syncedLyrics":"[00:01]Display test\n[01:54]End test"})
    }

    #[test]
    fn exact_signature_escapes_and_rounds() {
        let mut r = record();
        r["trackName"] = json!("T + 曲");
        r["artistName"] = json!("A&B");
        let got = find("T + 曲", "A&B", "Album", 119_750, |path| {
            assert_eq!(path, "/api/get?track_name=T%20%2B%20%E6%9B%B2&artist_name=A%26B&album_name=Album&duration=120");
            Ok(r.to_string().into_bytes())
        }).unwrap();
        assert_eq!(got[0].at_ms, 1000);
    }

    #[test]
    fn missing_album_and_strict_version_filter() {
        let mut versions = Vec::new();
        for (field, value) in [
            ("artistName", json!("B")),
            ("trackName", json!("T - Live")),
            ("duration", json!(122.01)),
        ] {
            let mut r = record();
            r[field] = value;
            versions.push(r);
        }
        let got = find("T", "A", "", 120_000, |path| {
            assert_eq!(path, "/api/search?track_name=T&artist_name=A");
            Ok(json!(versions).to_string().into_bytes())
        });
        assert_eq!(got, Err(Error::NotFound));
    }

    #[test]
    fn third_request_can_match_credit_in_artist_instead_of_title() {
        let mut hits = 0;
        let got = find("T (feat. B)", "A", "Album", 120_000, |path| {
            hits += 1;
            if hits < 3 {
                return Err(Error::NotFound);
            }
            assert_eq!(path, "/api/search?track_name=T&artist_name=A");
            let mut wrong = record();
            wrong["artistName"] = json!("A, C");
            wrong["syncedLyrics"] = json!("[00:01]Wrong\n[01:52]End");
            let mut right = record();
            right["artistName"] = json!("A, B");
            Ok(json!([wrong, right]).to_string().into_bytes())
        })
        .unwrap();
        assert_eq!(got[0].text, "Display test");
        assert_eq!(hits, 3);
    }

    #[test]
    fn skip_plain_text_and_avoid_ambiguous_timing() {
        let mut plain = record();
        plain["syncedLyrics"] = json!(null);
        let mut alt = record();
        alt["duration"] = json!(121);
        assert!(find("T", "A", "Album", 120_000, |path| {
            if path.starts_with("/api/get?") {
                return Ok(plain.to_string().into_bytes());
            }
            Ok(json!([plain, alt]).to_string().into_bytes())
        })
        .is_ok());
        alt["duration"] = json!(150);
        assert_eq!(
            find("T", "A", "", 0, |_| Ok(json!([alt, record()])
                .to_string()
                .into_bytes())),
            Err(Error::NotFound)
        );
        assert_eq!(
            find("T", "A", "", 0, |_| Ok(json!([plain])
                .to_string()
                .into_bytes())),
            Err(Error::Unsynced)
        );
    }

    #[test]
    fn imperfect_rows_do_not_hide_a_valid_alternative() {
        let mut placeholder = record();
        placeholder["syncedLyrics"] = json!("[0:00]Placeholder");
        let mut overrun = record();
        overrun["syncedLyrics"] = json!("[0:00]A\n[05:00]B");
        let mut instrumental = record();
        instrumental["instrumental"] = json!(true);
        let rows = json!([null, instrumental, placeholder, overrun, record()]);
        let lines = find("T", "A", "", 120000, |_| Ok(rows.to_string().into_bytes())).unwrap();
        assert_eq!(lines[0].text, "Display test");
        let mut early = record();
        early["duration"] = json!(118);
        let mut late = record();
        late["duration"] = json!(122);
        let rows = json!([record(), early, late]);
        assert_eq!(
            find("T", "A", "", 0, |_| Ok(rows.to_string().into_bytes())),
            Err(Error::NotFound)
        );
    }

    #[test]
    fn stop_on_transport_error_or_instrumental() {
        for error in [Error::Network, Error::RateLimited] {
            let mut calls = 0;
            assert_eq!(
                find("T", "A", "Album", 120_000, |_| {
                    calls += 1;
                    Err(error.clone())
                }),
                Err(error)
            );
            assert_eq!(calls, 1);
        }
        let mut item = record();
        item["instrumental"] = json!(true);
        assert_eq!(
            find("T", "A", "Album", 120_000, |_| Ok(item
                .to_string()
                .into_bytes())),
            Err(Error::Instrumental)
        );
        assert_eq!(
            find("T", "A", "", 120_000, |_| Ok(b"{}".to_vec())),
            Err(Error::InvalidData)
        );
    }
}
