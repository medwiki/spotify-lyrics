//! NetEase Cloud Music. Search metadata first, then request the original
//! time-stamped text for a matching recording. Never follow URLs from replies.
use crate::{
    app::Request,
    lookup::{credits, encode, key, simplified, Error},
    lrc::{self, Line},
    providers::{cjk, same_credit},
};
use serde_json::Value;

fn response(body: &[u8]) -> Result<Value, Error> {
    let value: Value = serde_json::from_slice(body).map_err(|_| Error::InvalidData)?;
    match value["code"].as_i64() {
        Some(200) => Ok(value),
        Some(404) => Err(Error::NotFound),
        Some(429 | 503 | -460) => Err(Error::RateLimited),
        Some(_) => Err(Error::Network),
        None => Err(Error::InvalidData),
    }
}

fn aliases<'a>(item: &'a Value, field: &str) -> impl Iterator<Item = &'a str> {
    item.get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(10)
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 512)
}

#[derive(Debug)]
struct Candidate {
    id: u64,
    ms: i64,
    rank: (bool, bool, bool, u64),
}

fn candidate(job: &Request, row: &Value) -> Option<Candidate> {
    let song = &job.song;
    let id = row["id"].as_u64().filter(|&v| v > 0)?;
    let ms = row["dt"]
        .as_i64()
        .filter(|v| (1..=86_400_000).contains(v))?;
    let delta = ms.abs_diff(job.duration_ms);
    if job.duration_ms > 0 && delta > 2400 {
        return None;
    }
    let title = row["name"].as_str()?.trim();
    let artists = row["ar"].as_array()?;
    let first = artists.first()?;
    let artist = first["name"].as_str()?.trim();
    if title.is_empty() || artist.is_empty() || title.len() > 1024 || artist.len() > 512 {
        return None;
    }
    let album = !song.album.trim().is_empty()
        && row["al"]["name"]
            .as_str()
            .is_some_and(|a| key(a) == key(&song.album));
    let exact = key(title) == key(&song.title) && key(artist) == key(&song.artist);
    if job.duration_ms <= 0 && (!exact || (!song.album.trim().is_empty() && !album)) {
        return None;
    }

    // The first artist is the primary credit. Do not match a guest alone,
    // and preserve the others for explicit "feat." conflict checks.
    let guests = artists
        .iter()
        .skip(1)
        .take(8)
        .filter_map(|a| a["name"].as_str())
        .filter(|a| !a.is_empty() && a.len() <= 512)
        .collect::<Vec<_>>()
        .join(", ");
    let mut names = aliases(first, "alias")
        .chain(aliases(first, "alia"))
        .chain(aliases(first, "tns"));
    let matches = |name: &str| {
        let credit = if guests.is_empty() {
            name.to_string()
        } else {
            format!("{name}, {guests}")
        };
        if same_credit(song, title, &credit) {
            return true;
        }
        // Song alia often contains a film or show title. Accept only a
        // dedicated translated title and never erase version suffixes.
        job.duration_ms > 0
            && !title.contains(['(', '[', '（', '【', '–', '—'])
            && !title.contains(" - ")
            && aliases(row, "tns").any(|t| cjk(t) != cjk(title) && same_credit(song, t, &credit))
    };
    let direct = (exact && guests.is_empty()) || matches(artist);
    if !direct && !names.any(matches) {
        return None;
    }
    Some(Candidate {
        id,
        ms,
        rank: (
            !exact,
            !album,
            !direct,
            if job.duration_ms > 0 { delta } else { 0 },
        ),
    })
}

fn candidates(job: &Request, body: &[u8]) -> Result<Vec<Candidate>, Error> {
    let root = response(body)?;
    let Some(rows) = root["result"]["songs"].as_array() else {
        return if root["result"]["songCount"].as_u64() == Some(0) {
            Ok(Vec::new())
        } else {
            Err(Error::InvalidData)
        };
    };
    let mut list = rows
        .iter()
        .take(10)
        .filter_map(|v| candidate(job, v))
        .collect::<Vec<_>>();
    list.sort_by_key(|c| c.rank);
    // Without a Spotify timeline, two different cuts cannot be distinguished.
    if job.duration_ms <= 0 {
        if let (Some(short), Some(long)) = (
            list.iter().map(|c| c.ms).min(),
            list.iter().map(|c| c.ms).max(),
        ) {
            if long - short > 2400 {
                return Err(Error::NotFound);
            }
        }
    }
    Ok(list)
}

fn original(ms: i64, body: &[u8]) -> Result<Vec<Line>, Error> {
    let root = response(body)?;
    // A single catalog's missing lyrics must not stop automatic fallback.
    if root["nolyric"] == true || root["uncollected"] == true {
        return Err(Error::NotFound);
    }
    let text = root["lrc"]["lyric"].as_str().ok_or(Error::Unsynced)?;
    if text.len() > 2 * 1024 * 1024 {
        return Err(Error::InvalidData);
    }
    let lines = lrc::parse(text);
    let mut content = lines.iter().filter(|l| !l.text.is_empty());
    let first = content.next().ok_or(Error::Unsynced)?;
    let last = content.next_back().ok_or(Error::Unsynced)?;
    // Reject single placeholders, credit-only snippets and timing from a
    // different cut. A long instrumental outro is still possible.
    if first.at_ms < -3000
        || last.at_ms > ms + 3000
        || last.at_ms < ms / 4
        || last.at_ms.saturating_sub(first.at_ms) < (ms / 10).min(8000)
    {
        return Err(Error::Unsynced);
    }
    Ok(lines)
}

pub fn find(
    job: &Request,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, Error>,
) -> Result<Vec<Line>, Error> {
    let (title, artist, _) = credits(job.song.title.trim(), job.song.artist.trim());
    if title.is_empty() || artist.is_empty() {
        return Err(Error::NotFound);
    }
    let mut search = |term: &str| {
        let path = format!("/api/cloudsearch/pc?s={}&type=1&limit=10", encode(term));
        match get(&path) {
            Ok(bytes) => candidates(job, &bytes),
            Err(Error::NotFound) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    };
    let query = format!("{title} {artist}");
    let mut list = search(&query)?;
    // Only compute a second query when localization could recover a miss.
    if list.is_empty() && cjk(&query) {
        list = search(simplified(&query).as_deref().unwrap_or(title))?;
    }
    let first = list.first().ok_or(Error::NotFound)?;
    let alternate = list.iter().find(|c| c.id != first.id);
    let mut reason = Error::NotFound;
    for item in std::iter::once(first).chain(alternate) {
        // Leaving tv out avoids downloading a translation we never display.
        let path = format!("/api/song/lyric?os=pc&id={}&lv=-1", item.id);
        match get(&path).and_then(|bytes| original(item.ms, &bytes)) {
            Ok(lines) => return Ok(lines),
            Err(Error::NotFound) => (),
            Err(Error::Unsynced) => reason = Error::Unsynced,
            Err(error) => return Err(error),
        }
    }
    Err(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::Song, providers::Provider};
    use serde_json::json;

    fn job() -> Request {
        Request {
            provider: Provider::Auto,
            id: 3,
            song: Song {
                title: "試験 & +".into(),
                artist: "가수".into(),
                album: "Album".into(),
            },
            duration_ms: 120_000,
        }
    }
    fn row(id: u64) -> Value {
        json!({"id":id, "name":"試験 & +", "ar":[{"name":"가수"}], "dt":120000, "al":{"name":"Album"}})
    }
    fn data(rows: Vec<Value>) -> Vec<u8> {
        json!({"code":200,"result":{"songs":rows}})
            .to_string()
            .into_bytes()
    }
    fn original_data() -> Vec<u8> {
        json!({"code":200, "lrc":{"lyric":"[00:01.25]Test A\n[01:41]Test B"},
        "tlyric":{"lyric":"[00:01.25]Test C\n[01:41]Test D"}})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn encoded_search_then_metadata_match_and_original_only() {
        let mut aliased = row(42);
        aliased["ar"] = json!([{"name":"Artist","tns":null,"alias":["가수"]}]);
        let mut calls = 0;
        let result = find(&job(), |path| {
            calls += 1;
            if calls == 1 {
                assert_eq!(path, "/api/cloudsearch/pc?s=%E8%A9%A6%E9%A8%93%20%26%20%2B%20%EA%B0%80%EC%88%98&type=1&limit=10");
                return Ok(data(vec![Value::Null, aliased.clone()]));
            }
            assert_eq!(path, "/api/song/lyric?os=pc&id=42&lv=-1");
            Ok(original_data())
        }).unwrap();
        assert_eq!(calls, 2);
        assert_eq!(
            result[0],
            Line {
                at_ms: 1250,
                text: "Test A".into()
            }
        );
    }

    #[test]
    fn reject_versions_guests_and_ambiguous_lengths() {
        let mut bad = row(1);
        bad["name"] = json!("試験 & + (Live)");
        bad["alia"] = json!(["試験 & +"]);
        let mut guest = row(2);
        guest["ar"] = json!([{"name":"Other"},{"name":"가수"}]);
        let mut longer = row(3);
        longer["dt"] = json!(140000);
        assert!(candidates(&job(), &data(vec![bad, guest, longer.clone()]))
            .unwrap()
            .is_empty());
        let mut unknown = job();
        unknown.duration_ms = 0;
        assert!(matches!(
            candidates(&unknown, &data(vec![row(1), longer])),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn reject_sparse_or_invalid_timing_and_non_lyrics() {
        for text in [
            "",
            "[00:00]Placeholder",
            "[00:00]A\n[00:01]B",
            "[00:00]A\n[03:26]B",
        ] {
            assert_eq!(
                original(
                    120000,
                    &json!({"code":200,"lrc":{"lyric":text}})
                        .to_string()
                        .into_bytes()
                ),
                Err(Error::Unsynced)
            );
        }
        for flag in ["nolyric", "uncollected"] {
            let body = json!({"code":200, (flag):true});
            assert_eq!(
                original(120000, &body.to_string().into_bytes()),
                Err(Error::NotFound)
            );
        }
    }

    #[test]
    fn limited_requests_skip_duplicate_ids_and_stop_on_rate_limit() {
        let mut calls = Vec::new();
        let got = find(&job(), |path| {
            calls.push(path.to_owned());
            match calls.len() {
                1 => Ok(data(vec![])),
                2 => Ok(data(vec![row(1), row(1), row(2), row(3)])),
                3 => Ok(br#"{"code":200,"nolyric":true}"#.to_vec()),
                4 => Ok(original_data()),
                _ => panic!("request bound exceeded"),
            }
        });
        assert!(got.is_ok());
        assert_ne!(calls[0], calls[1]);
        assert!(calls[3].contains("&id=2&"));
        let mut hits = 0;
        let limited = find(&job(), |_| {
            hits += 1;
            Ok(br#"{"code":429}"#.to_vec())
        });
        assert_eq!(limited, Err(Error::RateLimited));
        assert_eq!(hits, 1);
    }
}
