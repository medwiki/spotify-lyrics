//! Optional iTunes Search metadata fallback. The original Spotify identity
//! remains authoritative. Only a secondary lookup uses this localized credit.
use crate::{
    app::{Request, Song},
    lookup::{credits, encode, key, Error},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Kana,
    Hangul,
    Han,
    Other,
}

fn script(text: &str) -> Script {
    let mut result = Script::Other;
    for c in text.chars() {
        match c as u32 {
            0x3041..=0x3096 | 0x30a1..=0x30fa | 0xff66..=0xff9d => return Script::Kana,
            0xac00..=0xd7af | 0x1100..=0x11ff | 0x3130..=0x318f => return Script::Hangul,
            0x3400..=0x9fff | 0x20000..=0x2fa1f => result = Script::Han,
            _ => {}
        }
    }
    result
}

// The Japanese store localizes many romanized credits. Taiwan also carries
// Mandarin releases missing from the CN storefront. Avoid a multi-region crawl.
fn market(s: &Song) -> &'static str {
    let hint = script(&format!("{} {} {}", s.title, s.artist, s.album));
    match hint {
        Script::Kana | Script::Other => "JP&lang=ja_jp",
        Script::Han => "TW",
        Script::Hangul => "KR",
    }
}

fn version(s: &str) -> bool {
    let normalized = key(s);
    normalized.split_whitespace().any(|w| {
        matches!(
            w,
            "live"
                | "concert"
                | "instrumental"
                | "karaoke"
                | "cover"
                | "tribute"
                | "remix"
                | "mix"
                | "demo"
                | "acoustic"
                | "remaster"
                | "remastered"
                | "edit"
                | "ver"
                | "version"
                | "remake"
                | "sped"
                | "slowed"
                | "nightcore"
                | "inst"
                | "short"
                | "tv"
                | "reprise"
                | "unplugged"
        )
    }) || [
        "カラオケ",
        "ライブ",
        "アコースティック",
        "カバー",
        "オルゴール",
        "リミックス",
        "现场",
        "現場",
        "演唱会",
        "演唱會",
        "伴奏",
        "翻唱",
        "纯音乐",
        "純音樂",
        "混音",
        "重制",
        "라이브",
        "커버",
        "반주",
        "리믹스",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
}

fn alternate(s: &Song) -> bool {
    version(&s.title) || version(&s.album)
}

fn valid(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

// Only one credit may change. A same-script replacement like a different
// English title by the same singer is too uncertain even for a similar runtime.
fn cross_script(a: &str, b: &str) -> bool {
    let (a, b) = (script(a), script(b));
    (a == Script::Other) != (b == Script::Other)
}

fn fits(original: &Song, candidate: &Song) -> bool {
    if !valid(&candidate.artist) || !valid(&candidate.title) || alternate(candidate) {
        return false;
    }
    let (title, main, guest) = credits(&original.title, &original.artist);
    let (alt, artist, feature) = credits(&candidate.title, &candidate.artist);
    if guest != feature || main.is_empty() || title.is_empty() {
        return false;
    }
    let same_title = key(title) == key(alt);
    let same_artist = key(main) == key(artist);
    match (same_title, same_artist) {
        (true, false) => cross_script(main, artist),
        (false, true) => cross_script(title, alt),
        _ => false,
    }
}

pub fn localized(
    job: &Request,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, Error>,
) -> Result<Song, Error> {
    let s = &job.song;
    if job.duration_ms <= 0 || !valid(&s.title) || !valid(&s.artist) || alternate(s) {
        return Err(Error::NotFound);
    }
    let query = encode(&format!("{} {}", s.title.trim(), s.artist.trim()));
    let path = format!(
        "/search?term={query}&country={}&entity=song&media=music&limit=4",
        market(s)
    );
    let bytes = get(&path)?;
    if bytes.len() > 512 * 1024 {
        return Err(Error::InvalidData);
    }
    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidData)?;
    let rows = doc["results"].as_array().ok_or(Error::InvalidData)?;
    let mut best: Option<((bool, u64), Song)> = None;
    for row in rows.iter().take(4) {
        // Ignore incomplete entries and reject unrelated cuts before copying strings.
        let Some(ms) = row["trackTimeMillis"].as_i64() else {
            continue;
        };
        let delta = job.duration_ms.abs_diff(ms);
        if row["kind"] != "song" || ms <= 0 || delta > 1800 {
            continue;
        }
        let (Some(title), Some(artist)) = (row["trackName"].as_str(), row["artistName"].as_str())
        else {
            continue;
        };
        let candidate = Song {
            title: title.trim().to_owned(),
            artist: artist.trim().to_owned(),
            album: row["collectionName"]
                .as_str()
                .filter(|a| valid(a))
                .unwrap_or_default()
                .trim()
                .to_owned(),
        };
        if !fits(s, &candidate) {
            continue;
        }
        let rank = (
            s.album.is_empty() || key(&s.album) != key(&candidate.album),
            delta,
        );
        if let Some((old, prior)) = &best {
            // Reissues are common. Conflicting names are ambiguous, even if
            // one happens to be a few milliseconds closer than the other.
            if key(&candidate.title) != key(&prior.title)
                || key(&candidate.artist) != key(&prior.artist)
            {
                return Err(Error::NotFound);
            }
            if rank >= *old {
                continue;
            }
        }
        best = Some((rank, candidate));
    }
    best.map(|(_, track)| track).ok_or(Error::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::Provider;
    use serde_json::{json, Value};

    fn request(title: &str, artist: &str) -> Request {
        Request {
            provider: Provider::Auto,
            id: 1,
            duration_ms: 120000,
            song: Song {
                title: title.into(),
                artist: artist.into(),
                album: String::new(),
            },
        }
    }
    fn row(title: &str, artist: &str, ms: i64) -> Value {
        json!({"kind":"song","trackName":title,"artistName":artist,"trackTimeMillis":ms,"collectionName":"Album"})
    }
    fn reply(rows: &[Value]) -> Vec<u8> {
        json!({"results":rows}).to_string().into_bytes()
    }

    #[test]
    fn single_encoded_lookup_with_one_matching_credit() {
        let mut n = 0;
        let result=localized(&request("A + B","Unit & 2"),|p|{
            n+=1;
            assert_eq!(p,"/search?term=A%20%2B%20B%20Unit%20%26%202&country=JP&lang=ja_jp&entity=song&media=music&limit=4");
            Ok(reply(&[row("曲名","Unit & 2",120300)]))
        }).unwrap();
        assert_eq!(n, 1);
        assert_eq!(result.title, "曲名");
        assert_eq!(result.artist, "Unit & 2");
    }

    #[test]
    fn localized_artist_and_regional_storefronts() {
        for (name, region) in [("曲目", "TW"), ("テスト", "JP"), ("테스트", "KR")] {
            let r = localized(&request(name, "Sample"), |p| {
                assert!(p.contains(&format!("&country={region}&")));
                Ok(reply(&[row(name, "歌手", 120600)]))
            })
            .unwrap();
            assert_eq!(r.artist, "歌手");
        }
    }

    #[test]
    fn rejects_weak_matches_and_alternate_versions() {
        for candidate in [
            row("歌", "Other", 120000),
            row("Different title", "Sample", 120000),
            row("歌", "Sample", 122000),
            row("歌 (Live)", "Sample", 120000),
            row("歌 (feat. X)", "Sample", 120000),
            row("歌 (伴奏)", "Sample", 120000),
            row("歌", "Sample", 0),
            row("Title", "Sample", 120000),
        ] {
            assert_eq!(
                localized(&request("Title", "Sample"), |_| Ok(reply(
                    std::slice::from_ref(&candidate)
                ))),
                Err(Error::NotFound)
            );
        }
        let mut job = request("Title", "Sample");
        job.duration_ms = 0;
        assert_eq!(
            localized(&job, |_| panic!("no lookup without duration")),
            Err(Error::NotFound)
        );
    }

    #[test]
    fn incomplete_metadata_does_not_hide_usable_alias() {
        let mut good = row("歌", "Sample", 120000);
        good["collectionName"] = Value::Null;
        let result = localized(&request("Title", "Sample"), |_| {
            Ok(reply(&[Value::Null, good.clone()]))
        })
        .unwrap();
        assert_eq!(result.title, "歌");
        assert!(result.album.is_empty());
    }
    #[test]
    fn album_breaks_tie_only_for_duplicate_credits() {
        let mut job = request("Title", "Sample");
        job.song.album = "Album".to_owned();
        let mut alt = row("歌", "Sample", 120000);
        alt["collectionName"] = json!("EP");
        let result = localized(&job, |_| {
            Ok(reply(&[alt.clone(), row("歌", "Sample", 120060)]))
        })
        .unwrap();
        assert_eq!(result.album, "Album");
        assert_eq!(
            localized(&job, |_| Ok(reply(&[
                alt.clone(),
                row("別曲", "Sample", 120010)
            ]))),
            Err(Error::NotFound)
        );
    }
}
