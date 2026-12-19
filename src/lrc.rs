//! Dependency-free line-timed lyrics. All times are signed milliseconds.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub at_ms: i64,
    pub text: String,
}

/// Return the last cue at or before this position, including explicit blank cues.
pub fn current_index(lines: &[Line], position_ms: i64) -> Option<usize> {
    lines
        .partition_point(|line| line.at_ms <= position_ms)
        .checked_sub(1)
}

/// Accept mm:ss and decimal seconds. Truncate extra precision without floats.
fn timestamp(tag: &str) -> Option<i64> {
    let (min, rest) = tag.trim().split_once(':')?;
    let (sec, fraction) = match rest.split_once(['.', ',']) {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (rest, ""),
    };
    if sec.len() > 2
        || ![min, sec, fraction]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let seconds = sec.parse::<i64>().ok()?;
    if seconds >= 60 {
        return None;
    }
    let ms: i64 = fraction
        .bytes()
        .zip([100, 10, 1])
        .map(|(digit, scale)| i64::from(digit - b'0') * scale)
        .sum();
    min.parse::<i64>()
        .ok()?
        .checked_mul(60_000)?
        .checked_add(seconds * 1000 + ms)
}

/// Remove enhanced LRC word times while preserving ordinary angle brackets.
fn clean_text(raw: &str) -> String {
    let mut text = String::new();
    let mut start = None;
    let mut copied = 0;
    for (i, delimiter) in raw.match_indices(['<', '>']) {
        if delimiter == "<" {
            start = Some(i);
        } else if let Some(begin) = start.take() {
            if timestamp(&raw[begin + 1..i]).is_some() {
                text.push_str(&raw[copied..begin]);
                copied = i + 1;
            }
        }
    }
    text.push_str(&raw[copied..]);
    text.trim().replace('\0', "")
}

/// Parse LRC text, preserving the source order of translations at equal times.
pub fn parse(input: &str) -> Vec<Line> {
    parse_lines(input, true)
}

/// LyricsDB lists the original before romanization and translations. A stable
/// time sort keeps that first line even when other lines are out of order.
pub fn parse_original(input: &str) -> Vec<Line> {
    parse_lines(input, false)
}

fn parse_lines(input: &str, bilingual: bool) -> Vec<Line> {
    let mut offset = 0_i64;
    let mut cues = Vec::new();
    // Bound expansion of malformed lines with many tags and one large payload.
    let mut text_budget = 8 * 1024 * 1024_usize;
    for raw in input.trim_start_matches('\u{feff}').split(['\n', '\r']) {
        let mut rest = raw.trim();
        let mut times = Vec::new();
        while let Some((tag, tail)) = rest.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if let Some(time) = timestamp(tag) {
                times.push(time);
            } else if times.is_empty() {
                if let Some((name, value)) = tag.split_once(':') {
                    if name.trim().eq_ignore_ascii_case("offset") {
                        offset = value.trim().parse().unwrap_or(offset);
                    }
                }
            } else {
                break; // Preserve bracketed text after a time.
            }
            rest = tail.trim_start();
        }
        if times.is_empty() {
            continue;
        }
        let text = clean_text(rest);
        let bytes = times
            .len()
            .saturating_mul(text.len() + std::mem::size_of::<Line>());
        if bytes > text_budget {
            continue;
        }
        text_budget -= bytes;
        cues.extend(times.into_iter().map(|at_ms| Line {
            at_ms,
            text: text.clone(),
        }));
    }

    cues.sort_by_key(|line| line.at_ms);
    let mut result: Vec<Line> = Vec::new();
    for mut line in cues {
        // A positive LRC offset advances the display. Keep negative times so
        // cues shifted before playback retain their order at position zero.
        line.at_ms = line.at_ms.saturating_sub(offset);
        if let Some(prev) = result.last_mut().filter(|p| p.at_ms == line.at_ms) {
            if !line.text.is_empty()
                && line.text != prev.text
                && (bilingual || prev.text.is_empty())
            {
                if !prev.text.is_empty() {
                    prev.text.push_str("  /  ");
                }
                prev.text.push_str(&line.text);
            }
        } else {
            result.push(line);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_bom_unicode_and_word_times() {
        let lines = parse("\u{feff}[ar:Test]\r\n[ti:編號]\r[00:00.25] <00:00.25>測<00:00.40>試 <A> 🧪\r\n[00:01][B] 2 < 3");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "測試 <A> 🧪");
        assert_eq!(lines[1].text, "[B] 2 < 3");
    }

    #[test]
    fn repeated_cues_sorted_with_precise_fractions() {
        let lines = parse("[02:03.1239] [0:05.1] A\n[00:02.34] B\n[0:05,003] C\n[100:02] D");
        let times: Vec<_> = lines.iter().map(|l| l.at_ms).collect();
        assert_eq!(times, [2340, 5003, 5100, 123123, 6002000]);
        assert_eq!(lines[2].text, lines[3].text);
    }

    #[test]
    fn seek_and_explicit_gap() {
        let lines = parse("[0:01] A\n[0:02]  \n[0:03] B");
        assert_eq!(current_index(&lines, 999), None);
        assert_eq!(current_index(&lines, 1000), Some(0));
        assert_eq!(current_index(&lines, 2999), Some(1));
        assert!(lines[1].text.is_empty());
        assert_eq!(current_index(&lines, 3000), Some(2));
        assert_eq!(current_index(&lines, 1010), Some(0));
        assert_eq!(current_index(&[], 50), None);
    }

    #[test]
    fn offset_is_global_and_can_be_negative() {
        let lines = parse("[0:00.1] A\n[0:00.2] B\n[Offset: +300]\n[offset:invalid]");
        assert_eq!(lines[0].at_ms, -200);
        assert_eq!(current_index(&lines, 0), Some(1));
        assert_eq!(parse("[offset:-120]\n[0:02] X")[0].at_ms, 2120);
    }

    #[test]
    fn translations_keep_file_order() {
        let lines = parse("[0:03]\n[0:03] A\n[0:03] A\n[0:05] C\n[0:03.00] 甲\n[0:03.000]");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "A  /  甲");
    }

    #[test]
    fn reject_invalid_times_and_overflow() {
        let bad = "plain\n[00:60] X\n[0:00.] X\n[00:0a] X\n[-1:01] X\n[0:02.３] X\n[9223372036854775807:01] X\n[00:01";
        assert!(parse(bad).is_empty());
        let lines = parse("[offset:-9223372036854775808]\n[0:01] X");
        assert_eq!(lines[0].at_ms, i64::MAX);
    }
}
