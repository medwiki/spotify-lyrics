//! Public, read-only lyrics APIs and explicit browser actions. The choice
//! Auto is never a network destination. Local files are resolved earlier.
use crate::{
    app::{Answer, Request, Song},
    lookup::{self, encode, key, Error},
    lrc::{self, Line},
};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Auto,
    Classic,
    NetEase,
    Better,
    LyricsDb,
    // Transport destination only. Cannot be selected or saved as a lyrics service.
    #[serde(skip)]
    Apple,
    LrcLib,
    LrcApi,
    Amll,
}
impl Provider {
    pub fn host(self) -> Option<&'static str> {
        match self {
            Self::LrcLib => Some("lrclib.net"),
            Self::LrcApi => Some("api.lrc.cx"),
            Self::Amll => Some("api.amll.dev"),
            Self::NetEase => Some("music.163.com"),
            Self::Better => Some("api.betterlyrics.org"),
            Self::LyricsDb => Some("lyricsdb.kollod.dev"),
            Self::Apple => Some("itunes.apple.com"),
            Self::Classic | Self::Auto => None,
        }
    }
    pub fn allows(self, path: &str) -> bool {
        (match self {
            Self::Classic | Self::Auto => false,
            Self::NetEase => {
                path.starts_with("/api/cloudsearch/pc?s=")
                    || path.starts_with("/api/song/lyric?os=pc&id=")
            }
            Self::LyricsDb => path.starts_with("/api/lyrics/fuzzy?title="),
            Self::Better => path.starts_with("/getLyrics?s="),
            Self::Apple => path.starts_with("/search?term="),
            Self::LrcLib => path.starts_with("/api/search?") || path.starts_with("/api/get?"),
            Self::LrcApi => path.starts_with("/jsonapi?"),
            Self::Amll => path.starts_with("/v1/lrclib/search?"),
        }) && path.len() <= 8192
            && path
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\'))
    }
    pub fn is_catalog(self) -> bool {
        !matches!(self, Self::Auto | Self::Classic | Self::Apple)
    }
    fn path(self, job: &Request) -> String {
        let s = &job.song;
        let (t, a) = (encode(s.title.trim()), encode(s.artist.trim()));
        match self {
            Self::Better => format!(
                "/getLyrics?s={t}&a={a}&al={}&d={}",
                encode(s.album.trim()),
                job.duration_ms.max(0).saturating_add(500) / 1000
            ),
            Self::LyricsDb => {
                let mut query=format!("/api/lyrics/fuzzy?title={t}&artist={a}&format=lrc&translation=none&pronunciation=none");
                if job.duration_ms > 0 {
                    let seconds = job.duration_ms.saturating_add(500) / 1000;
                    query.push_str(&format!("&duration={seconds}"));
                }
                query
            }
            Self::LrcApi => format!("/jsonapi?title={t}&artist={a}"),
            Self::Amll => format!("/v1/lrclib/search?track_name={t}&artist_name={a}"),
            _ => String::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Site {
    PetitLyrics,
    Melon,
    NetEase,
}
impl Site {
    pub fn url(self, song: &Song) -> Option<String> {
        if song.title.trim().is_empty() {
            return None;
        }
        let title = encode(song.title.trim());
        let query = encode(format!("{} {}", song.title.trim(), song.artist.trim()).trim());
        let url = match self {
            // Title-only also finds tracks whose artist is credited in another script.
            Self::PetitLyrics => format!("https://petitlyrics.com/search_lyrics?title={title}"),
            Self::Melon => format!("https://www.melon.com/search/song/index.htm?q={query}"),
            Self::NetEase => format!("https://music.163.com/#/search/m/?s={query}&type=1"),
        };
        (url.len() < 2048).then_some(url)
    }
}

pub(crate) fn cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c as u32,
            0x3040..=0x30ff | 0x3400..=0x9fff | 0xac00..=0xd7af |
            0xff66..=0xff9f | 0x1100..=0x11ff | 0x3130..=0x318f | 0x20000..=0x2fa1f
        )
    })
}
fn artist_keys(s: &str) -> Vec<String> {
    let mut keys = vec![key(s)];
    if !s.ends_with([')', '）']) {
        return keys;
    }
    let folded: String = s.nfkc().collect();
    // Only accept bilingual aliases, not arbitrary abbreviations or substrings.
    if let Some((base, alias)) = folded.strip_suffix(')').and_then(|t| t.rsplit_once('(')) {
        let (base, alias) = (base.trim(), alias.trim());
        if !base.is_empty()
            && !alias.is_empty()
            && cjk(base) != cjk(alias)
            && !base.contains('(')
            && !matches!(
                key(alias).as_str(),
                "live" | "remix" | "cover" | "official" | "band"
            )
        {
            keys.extend([key(base), key(alias)]);
        }
    }
    keys
}
pub(crate) fn same_credit(song: &Song, title: &str, artist: &str) -> bool {
    if song.artist.trim().is_empty() || song.title.trim().is_empty() || artist.trim().is_empty() {
        return false;
    }
    let (target, main, guest) = lookup::credits(&song.title, &song.artist);
    let (other, credit, feature) = lookup::credits(title, artist);
    if target.is_empty()
        || key(target) != key(other)
        || (!guest.is_empty() && !feature.is_empty() && guest != feature)
    {
        return false;
    }
    let originals = artist_keys(main);
    artist_keys(credit)
        .iter()
        .any(|k| !k.is_empty() && originals.contains(k))
}

fn parse_catalog(p: Provider, job: &Request, body: &[u8]) -> Result<Vec<Line>, Error> {
    let mut best = None;
    let mut reason = Error::NotFound;
    let mut lengths = Vec::new();
    let duration = job.duration_ms;
    let s = &job.song;
    let (title, artist, album) = (key(&s.title), key(&s.artist), key(&s.album));
    for r in lookup::records(body)?.into_iter().take(40) {
        // AMLL reports the last lyric timestamp, not the recording length.
        // Reject wrong-length LrcAPI cuts before parsing their lyric bodies.
        let runtime = r.runtime().filter(|_| p == Provider::LrcApi);
        if duration > 0 && runtime.is_some_and(|ms| ms.abs_diff(duration) > 2400) {
            continue;
        }
        let same_artist = artist == key(&r.artist);
        let exact = same_artist && title == key(&r.title);
        let same_album = !album.is_empty() && r.album.as_deref().is_some_and(|a| key(a) == album);
        if !exact
            && (duration <= 0
                || (runtime.is_none() && !same_album)
                || !same_credit(s, &r.title, &r.artist))
        {
            continue;
        }
        let Some(raw) = r
            .lrc
            .filter(|s| !s.trim().is_empty() && s.len() <= 2 * 1024 * 1024)
        else {
            reason = Error::Unsynced;
            continue;
        };
        let lines = lrc::parse(&raw);
        let mut content = lines.iter().filter(|l| !l.text.is_empty());
        let (Some(first), Some(last)) = (content.next(), content.next_back()) else {
            reason = Error::Unsynced;
            continue;
        };
        let end = last.at_ms;
        if first.at_ms < -3000 || end <= 0 || (duration > 0 && end > duration.saturating_add(3000))
        {
            continue;
        }
        let delta = if duration <= 0 {
            lengths.push(runtime.unwrap_or(end));
            0
        } else if let Some(ms) = runtime {
            ms.abs_diff(duration)
        } else {
            let gap = duration.abs_diff(end);
            if gap > 90_000 || end < duration.saturating_mul(3) / 5 {
                continue;
            }
            gap
        };
        let rank = (runtime.is_none(), !same_album, !same_artist, delta);
        if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
            best = Some((rank, lines));
        }
    }
    if let (Some(a), Some(b)) = (lengths.iter().min(), lengths.iter().max()) {
        if a.abs_diff(*b) > 5_000 {
            return Err(Error::NotFound);
        }
    }
    best.map(|(_, lines)| lines).ok_or(reason)
}

pub(crate) fn good_score(score: &str) -> bool {
    score
        .trim_end_matches('\0')
        .trim()
        .parse::<f64>()
        .is_ok_and(|v| (0.90..=1.0).contains(&v))
}

// These endpoints return just the timing data. Check for partial, placeholder
// and overlong results before allowing them to stop the search.
fn validate_stream(lines: Vec<Line>, duration: i64) -> Result<Vec<Line>, Error> {
    let mut text = lines.iter().filter(|line| !line.text.trim().is_empty());
    let first = text.next().ok_or(Error::Unsynced)?.at_ms;
    let last = text.next_back().ok_or(Error::Unsynced)?.at_ms;
    if last <= first
        || (duration > 0
            && (last > duration.saturating_add(3000)
                || last < duration.saturating_mul(3) / 5
                || duration.saturating_sub(last) > 90_000))
    {
        return Err(Error::NotFound);
    }
    Ok(lines)
}

fn one(
    job: &Request,
    p: Provider,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, Error>,
) -> Result<Vec<Line>, Error> {
    use Provider::*;
    let s = &job.song;
    match p {
        Auto | Classic | Apple => Err(Error::InvalidData),
        NetEase => crate::netease::find(job, get),
        LrcLib => lookup::find(&s.title, &s.artist, &s.album, job.duration_ms, get),
        LrcApi | Amll => parse_catalog(p, job, &get(&p.path(job))?),
        Better => {
            #[derive(Deserialize)]
            struct Timings {
                ttml: Option<String>,
            }
            let data = get(&p.path(job))?;
            let response: Timings =
                serde_json::from_slice(&data).map_err(|_| Error::InvalidData)?;
            let xml = response.ttml.ok_or(Error::NotFound)?;
            validate_stream(crate::ttml::parse(&xml), job.duration_ms)
        }
        LyricsDb => {
            let data = get(&p.path(job))?;
            let raw = std::str::from_utf8(&data).map_err(|_| Error::InvalidData)?;
            validate_stream(lrc::parse_original(raw), job.duration_ms)
        }
    }
}

fn order(job: &Request) -> &[Provider] {
    use Provider::*;
    let cjk_name = cjk(&job.song.title) || cjk(&job.song.artist);
    match job.provider {
        Auto if cjk_name => &[NetEase, LrcApi, Amll, LrcLib, Better, LyricsDb],
        Auto => &[LrcLib, LrcApi, Amll, Better, LyricsDb, NetEase],
        Classic if cjk_name => &[LrcApi, Amll, LrcLib],
        Classic => &[LrcLib, LrcApi, Amll],
        _ => std::slice::from_ref(&job.provider),
    }
}

pub fn find(
    job: &Request,
    mut get: impl FnMut(Provider, &str) -> Result<Vec<u8>, Error>,
) -> Answer {
    use Provider::*;
    let s = &job.song;
    if s.artist.trim().is_empty() || s.title.trim().is_empty() {
        return Err(Error::NotFound);
    }
    let mut reason = Error::NotFound;
    let mut unavailable = Vec::new();
    for pass in 0..2 {
        // Only full automatic mode may consult a separate metadata service.
        let localized;
        let request = if pass == 0 {
            job
        } else {
            if job.provider != Auto || job.duration_ms <= 0 || unavailable.len() == order(job).len()
            {
                break;
            }
            let Ok(song) = crate::aliases::localized(job, |path| get(Apple, path)) else {
                break;
            };
            localized = Request { song, ..*job };
            &localized
        };
        for &p in order(request) {
            if unavailable.contains(&p) {
                continue;
            }
            match one(request, p, |path| get(p, path)) {
                Ok(lines) => return Ok((p, lines)),
                Err(Error::NotFound) => {}
                Err(e) => {
                    if matches!(e, Error::RateLimited | Error::Network) {
                        unavailable.push(p);
                    }
                    // A catalog's instrumental tag shouldn't suppress another hit.
                    if reason == Error::NotFound
                        || matches!(e, Error::Instrumental | Error::Unsynced)
                    {
                        reason = e;
                    }
                }
            }
        }
    }
    Err(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn job(artist: &str, title: &str) -> Request {
        Request {
            id: 9,
            duration_ms: 180_000,
            song: Song {
                artist: artist.into(),
                title: title.into(),
                album: String::new(),
            },
            provider: Provider::Auto,
        }
    }
    const SAMPLE: &str = "[00:01.25]First test\n[02:42.51]Second test";
    #[test]
    fn cjk_api_rejects_wrong_singer_and_version() {
        for (a, t) in [
            ("歌手甲", "测试"),
            ("テスト", "架空の曲"),
            ("가수", "시험곡"),
        ] {
            let data = json!([
                {"title":t,"artist":"bad","duration":180.0,"lrc":SAMPLE},
                {"title":format!("{t} - Live"),"artist":a,"duration":180,"lrc":SAMPLE},
                {"title":t,"artist":a,"duration":152.0,"lrc":SAMPLE}]);
            assert_eq!(
                parse_catalog(
                    Provider::LrcApi,
                    &job(a, t),
                    &serde_json::to_vec(&data).unwrap()
                ),
                Err(Error::NotFound)
            );
            let mut q = job(a, t);
            q.provider = Provider::Classic;
            let result = find(&q, |p, path| {
                assert_eq!(p, Provider::LrcApi);
                assert!(p.allows(path));
                Ok(serde_json::to_vec(
                    &json!([null,{"title":t,"artist":a,"duration":180.1,"lrc":SAMPLE}]),
                )
                .unwrap())
            })
            .unwrap();
            assert_eq!(result.0, Provider::LrcApi);
            assert_eq!(result.1[1].at_ms, 162510);
        }
    }
    #[test]
    fn different_language_aliases_and_unicode_normalization() {
        assert_eq!(key("ＡｂＣ　１２"), key("abc 12"));
        assert_eq!(key("ｶﾀｶﾅ"), key("カタカナ"));
        assert_eq!(key("가"), key("가"));
        assert!(same_credit(
            &job("가수 (Singer)", "곡").song,
            "곡",
            "Singer"
        ));
        assert!(!same_credit(&job("가수", "곡").song, "곡 (Remix)", "가수"));
    }
    #[cfg(windows)]
    #[test]
    fn traditional_and_simplified_match() {
        assert_eq!(key("風聲"), key("风声"));
    }
    #[test]
    fn amll_last_stamp_is_not_song_length() {
        let mut q = job("テスト", "歌");
        q.provider = Provider::Classic;
        let mut calls = Vec::new();
        let hit=find(&q,|p,path|{
            assert!(p.allows(path));calls.push(p);
            if p==Provider::LrcApi{return Err(Error::RateLimited)}
            Ok(serde_json::to_vec(&json!([{"trackName":"歌","artistName":"テスト","duration":162.5,"syncedLyrics":SAMPLE}])).unwrap())
        }).unwrap();
        assert_eq!(calls, [Provider::LrcApi, Provider::Amll]);
        assert_eq!(hit.0, Provider::Amll);
    }
    #[test]
    fn manual_provider_never_sends_to_another_host() {
        for p in [
            Provider::Amll,
            Provider::LrcApi,
            Provider::LrcLib,
            Provider::NetEase,
            Provider::LyricsDb,
            Provider::Better,
        ] {
            let mut q = job("ABC", "T & +#");
            q.provider = p;
            let r = find(&q, |provider, path| {
                assert_eq!(provider, p);
                assert!(p.allows(path) && p.host().is_some());
                assert!(path.contains("T%20%26%20%2B%23"));
                Err(Error::Network)
            });
            assert_eq!(r, Err(Error::Network));
        }
        assert!(!Provider::Auto.allows("/jsonapi?"));
        assert!(!Provider::LrcApi.allows("https://example.org/"));
        assert!(!Provider::LrcApi.allows("/jsonapi?x=\r\n"));
    }
    #[test]
    fn browser_search_stays_on_the_selected_domain() {
        let s = job("가수", "題 #/?&").song;
        let jp = Site::PetitLyrics.url(&s).unwrap();
        assert_eq!(
            jp,
            "https://petitlyrics.com/search_lyrics?title=%E9%A1%8C%20%23%2F%3F%26"
        );
        assert!(Site::Melon
            .url(&s)
            .unwrap()
            .ends_with("%20%EA%B0%80%EC%88%98"));
        assert!(Site::NetEase.url(&s).unwrap().ends_with("&type=1"));
    }

    #[test]
    fn malformed_and_bad_timing_never_become_matches() {
        let q = job("Test", "Track");
        for data in [
            "",
            "plain text",
            "[00:01]a",
            "[00:01]a\n[05:10]b",
            "[00:00]a\n[00:03]b",
        ] {
            let body = json!([{"artist":"Test","title":"Track","lrc":data}]);
            assert!(
                parse_catalog(Provider::Amll, &q, &serde_json::to_vec(&body).unwrap()).is_err()
            );
        }
        assert_eq!(
            parse_catalog(Provider::LrcApi, &q, b"<html>"),
            Err(Error::InvalidData)
        );
    }
    #[test]
    fn wrong_duration_is_not_an_unsynced_hit() {
        let q = job("Artist", "Track");
        let body = json!([{"artist":"Artist","title":"Track","duration":312.0,"lrc":null}]);
        assert_eq!(
            parse_catalog(Provider::LrcApi, &q, &body.to_string().into_bytes()),
            Err(Error::NotFound)
        );
    }
    #[test]
    fn english_queries_try_the_next_catalog_only_after_failure() {
        let q = job("Artist", "Song");
        let mut tried = Vec::new();
        let found = find(&q, |p, _| {
            tried.push(p);
            if p == Provider::LrcLib {
                return Err(Error::Network);
            }
            let row = json!([{"title":"Song","artist":"Artist","duration":180.1,"lrc":SAMPLE}]);
            Ok(serde_json::to_vec(&row).unwrap())
        })
        .unwrap();
        assert_eq!(tried, [Provider::LrcLib, Provider::LrcApi]);
        assert_eq!(found.0, Provider::LrcApi);
    }

    #[test]
    fn automatic_tries_new_sources_after_instrumental_and_bad_timings() {
        use Provider::*;
        let q = job("A", "T");
        let mut tried = vec![];
        let hit = find(&q, |p, path| {
            assert!(p.allows(path));
            tried.push(p);
            match p {
                LrcLib => Ok(
                    json!([{"trackName":"T","artistName":"A","duration":180,"instrumental":true}])
                        .to_string()
                        .into_bytes(),
                ),
                LrcApi => Err(Error::RateLimited),
                Amll => Err(Error::NotFound),
                Better => Ok(
                    json!({"ttml":r#"<tt><body><p begin="10s">A</p></body></tt>"#})
                        .to_string()
                        .into_bytes(),
                ),
                LyricsDb => {
                    assert!(path.ends_with("&translation=none&pronunciation=none&duration=180"));
                    Ok("[00:01]甲\n[02:45]乙\n[00:01]Second language"
                        .as_bytes()
                        .to_vec())
                }
                _ => panic!("unexpected host"),
            }
        })
        .unwrap();
        assert_eq!(tried, [LrcLib, LrcApi, Amll, Better, LyricsDb]);
        assert_eq!(hit.0, LyricsDb);
        assert_eq!(hit.1.len(), 2);
        assert_eq!(hit.1[0].text, "甲");
    }

    #[test]
    fn cached_ttml_received_with_utf8_album_and_duration() {
        let mut q = job("A&B", "Ｔ");
        q.song.album = "試 + #".into();
        q.provider = Provider::Better;
        q.duration_ms = 179600;
        let xml =
            r#"<tt><body><div><p begin="1s">甲</p><p begin="162.3s">乙</p></div></body></tt>"#;
        let hit = find(&q, |p, path| {
            assert!(p.allows(path));
            assert_eq!(
                path,
                "/getLyrics?s=%EF%BC%B4&a=A%26B&al=%E8%A9%A6%20%2B%20%23&d=180"
            );
            Ok(json!({"ttml":xml}).to_string().into_bytes())
        })
        .unwrap();
        assert_eq!(hit.1[1].at_ms, 162300);
    }

    #[test]
    fn expanded_mode_only_localizes_after_misses_and_respects_cooldowns() {
        use Provider::*;
        let q = job("Singer", "Test");
        let mut visited = vec![];
        let hit=find(&q,|p,path|{
            assert!(p.allows(path));
            visited.push(p);
            match p {
                Apple=>Ok(json!({"results":[{"kind":"song","trackName":"テスト","artistName":"Singer","trackTimeMillis":180150}]}).to_string().into_bytes()),
                NetEase=>Err(Error::Network),
                LrcApi if path.contains(&encode("テスト"))=>Ok(json!([{"artist":"Singer","title":"テスト","duration":180,"lrc":SAMPLE}]).to_string().into_bytes()),
                _=> Err(Error::NotFound)
            }
        }).unwrap();
        assert_eq!(hit.0, LrcApi);
        assert_eq!(
            visited,
            [LrcLib, LrcApi, Amll, Better, LyricsDb, NetEase, Apple, LrcApi]
        );
        assert_eq!(q.song.title, "Test");
    }

    #[test]
    fn classic_never_shares_metadata_with_new_hosts() {
        use Provider::*;
        let mut q = job("歌手", "測試");
        q.provider = Classic;
        let mut tried = vec![];
        assert_eq!(
            find(&q, |p, _| {
                tried.push(p);
                Err(Error::NotFound)
            }),
            Err(Error::NotFound)
        );
        assert_eq!(tried, [LrcApi, Amll, LrcLib]);
        assert!(serde_json::from_str::<Provider>(r#""apple""#).is_err());
    }

    #[test]
    fn fuzzy_quality_guards() {
        assert!(good_score(" 1.000\0"));
        assert!(good_score("0.900"));
        for x in ["", "nan", "1.001", "0.81", "invalid"] {
            assert!(!good_score(x));
        }
        for raw in ["[0:00]A", "[0:00]A\n[00:08]B", "[0:00]A\n[4:00]B"] {
            assert!(validate_stream(lrc::parse(raw), 180000).is_err());
        }
        assert!(validate_stream(lrc::parse("[0:05]A\n[4:16]B"), 318000).is_ok());
    }
}
