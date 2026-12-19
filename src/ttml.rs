//! Line-synchronized subset of the TTML used by Better Lyrics.
//! Timing in this dialect is absolute, even inside timed divisions.
use crate::lrc::Line;
use roxmltree::{Document, Node, ParsingOptions};

const MAX_INPUT: usize = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 32;
const MAX_NODES: u32 = 48_000;

// roxmltree 0.20 recursively descends elements. Bound depth BEFORE parsing.
// Skip comments, CDATA, processing instructions, and quoted attribute values
// so markup-like characters inside them cannot change the depth count.
fn bounded(mut rest: &str) -> Option<()> {
    if rest.len() > MAX_INPUT || rest.bytes().filter(|b| *b == b'=').count() > 100_000 {
        return None;
    }
    let mut depth = 0usize;
    let mut tags = 0u32;
    while let Some((_, tag)) = rest.split_once('<') {
        tags += 1;
        if tags > MAX_NODES * 2 {
            return None;
        }
        if let Some(s) = tag.strip_prefix("!--") {
            rest = s.split_once("-->")?.1;
        } else if let Some(s) = tag.strip_prefix("![CDATA[") {
            rest = s.split_once("]]>")?.1;
        } else if let Some(s) = tag.strip_prefix('?') {
            rest = s.split_once("?>")?.1;
        } else {
            if tag.starts_with('!') {
                return None;
            }
            let mut quote = None;
            let end = tag.bytes().position(|c| {
                if quote == Some(c) {
                    quote = None;
                } else if quote.is_none() && matches!(c, b'\'' | b'"') {
                    quote = Some(c);
                } else if quote.is_none() && c == b'>' {
                    return true;
                }
                false
            })?;
            if tag.starts_with('/') {
                depth = depth.checked_sub(1)?;
            } else if !tag[..end].ends_with('/') {
                depth += 1;
                if depth > MAX_DEPTH {
                    return None;
                }
            }
            rest = &tag[end + 1..];
        }
    }
    (depth == 0).then_some(())
}

fn time_ms(input: &str) -> Option<i64> {
    let integer = |part: &str| {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        part.parse::<i64>().ok()
    };
    let value = input.trim();
    if let Some(ms) = value.strip_suffix("ms") {
        return integer(ms);
    }
    let value = value.strip_suffix('s').unwrap_or(value);
    let mut clock = value.rsplit(':');
    let tail = clock.next()?;
    let (whole, fraction) = match tail.split_once('.') {
        Some((_, "")) => return None,
        Some(pair) => pair,
        None => (tail, ""),
    };
    let seconds = integer(whole)?;
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millis = fraction
        .bytes()
        .zip([100, 10, 1])
        .map(|(b, f)| i64::from(b - b'0') * f)
        .sum::<i64>();
    let mut value = seconds.checked_mul(1000)?.checked_add(millis)?;
    if let Some(minutes) = clock.next() {
        if seconds >= 60 {
            return None;
        }
        let minutes = integer(minutes)?;
        value = value.checked_add(minutes.checked_mul(60_000)?)?;
        if let Some(hours) = clock.next() {
            if minutes >= 60 || clock.next().is_some() {
                return None;
            }
            value = value.checked_add(integer(hours)?.checked_mul(3_600_000)?)?;
        }
    }
    Some(value)
}

fn omitted(node: Node<'_, '_>) -> bool {
    matches!(
        node.tag_name().name(),
        "metadata"
            | "head"
            | "translation"
            | "translations"
            | "romanization"
            | "phonetic"
            | "rt"
            | "rp"
    ) || node.attributes().any(|a| match a.name() {
        "role" => a.value().split_ascii_whitespace().any(|s| {
            matches!(
                s,
                "x-bg"
                    | "background"
                    | "x-background"
                    | "x-translation"
                    | "translation"
                    | "x-roman"
                    | "x-romanization"
                    | "x-transliteration"
                    | "x-phonetic"
                    | "phonetic"
                    | "x-pronunciation"
                    | "x-ruby"
                    | "x-romanized"
            )
        }),
        "ruby" => matches!(a.value(), "text" | "textContainer" | "delimiter"),
        "display" => a.value() == "none",
        _ => false,
    })
}
fn collect(node: Node<'_, '_>, text: &mut String, start: &mut Option<i64>) {
    for child in node.children() {
        if child.is_text() {
            let part = child.text().unwrap_or_default();
            if part.contains(['\n', '\r']) && part.trim().is_empty() {
                continue;
            }
            text.push_str(part);
        } else if child.is_element() && !omitted(child) {
            match child.tag_name().name() {
                "br" => text.push(' '),
                "span" | "ruby" | "rb" => {
                    if let Some(t) = child.attribute("begin").and_then(time_ms) {
                        *start = Some(start.map_or(t, |prev| prev.min(t)));
                    }
                    collect(child, text, start)
                }
                _ => {}
            }
        }
    }
}

/// Empty output denotes an invalid, unsynchronized, or unsupported document.
pub fn parse(xml: &str) -> Vec<Line> {
    if bounded(xml).is_none() {
        return Vec::new();
    }
    let opts = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
    };
    let Ok(doc) = Document::parse_with_options(xml, opts) else {
        return Vec::new();
    };
    let root = doc.root_element();
    if root.tag_name().name() != "tt" {
        return Vec::new();
    }
    let Some(body) = root.children().find(|n| n.tag_name().name() == "body") else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for p in body.descendants().filter(|n| n.tag_name().name() == "p") {
        if p.ancestors()
            .skip(1)
            .any(|n| n.tag_name().name() == "p" || omitted(n))
            || omitted(p)
        {
            continue;
        }
        let mut raw = String::new();
        let mut first = None;
        collect(p, &mut raw, &mut first);
        let Some(at_ms) = p.attribute("begin").and_then(time_ms).or(first) else {
            continue;
        };
        let text = raw.trim().replace(['\r', '\n', '\t'], " ");
        if !text.is_empty() && text.len() <= 16_384 {
            lines.push(Line { at_ms, text });
        }
    }
    lines.sort_by_key(|l| l.at_ms);
    let mut out: Vec<Line> = Vec::with_capacity(lines.len());
    for item in lines {
        if let Some(prev) = out.last_mut().filter(|n| n.at_ms == item.at_ms) {
            if prev.text != item.text && prev.text.len() + item.text.len() + 5 <= 16_384 {
                prev.text.push_str("  /  ");
                prev.text.push_str(&item.text);
            }
        } else {
            out.push(item);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps_in_both_catalogs() {
        for (s, ms) in [
            ("0.589", 589),
            ("1:02.10", 62_100),
            ("0:01:02.1001", 62_100),
            ("132.5s", 132_500),
            ("330ms", 330),
            ("3", 3000),
        ] {
            assert_eq!(time_ms(s), Some(ms));
        }
        for bad in [
            "-1",
            "0:60.000",
            "1:99:30.1",
            "0:1:2:3",
            "0.",
            "nan",
            "123456789123456789:1:2",
            "1:abc",
        ] {
            assert_eq!(time_ms(bad), None);
        }
    }
    #[test]
    fn preserves_explicit_gaps_and_concatenates_syllables() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:m="urn:ttml-meta">
          <head><metadata><p begin="0">not a cue</p></metadata></head>
          <body><div begin="1.2"><p begin="2.0"><span begin="2.1">A</span> <span begin="2.2">B</span> &amp; C<br/>D</p>
          <p begin="1.2"><span begin="1.2">日</span><span begin="1.4">本</span>！<span m:role="x-bg"><span>omit</span></span></p>
          <p><span begin="3.1">한국</span> <span>中文</span></p></div></body></tt>"#;
        let lines = parse(xml);
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.at_ms, l.text.as_str()))
                .collect::<Vec<_>>(),
            [(1200, "日本！"), (2000, "A B & C D"), (3100, "한국 中文")]
        );
    }
    #[test]
    fn ignores_extra_languages_and_ruby_text() {
        let xml = r#"<t:tt xmlns:t="urn:ttml" xmlns:m="urn:meta"><t:body>
        <t:p begin="1"><t:span m:ruby="base">例</t:span><t:span m:ruby="text">guide</t:span>
          <t:span m:role="x-translation">translation</t:span><t:span m:role="x-roman">romaji</t:span></t:p>
        <t:p begin="2" m:role="x-bg">background</t:p>
        <t:p begin="3"><t:span m:role="x-phonetic">pronunciation</t:span></t:p>
        </t:body></t:tt>"#;
        assert_eq!(
            parse(xml),
            [Line {
                at_ms: 1000,
                text: "例".into()
            }]
        );
    }
    #[test]
    fn validates_and_bounds_xml() {
        for invalid in [
            "<!DOCTYPE tt><tt><body><p begin='0'>A</p></body></tt>",
            "<tt>",
            "<tt><body><p>untimed</p></body></tt>",
            "<html><body><p begin='0'>x</p></body></html>",
        ] {
            assert!(parse(invalid).is_empty());
        }
        let nested = format!(
            "<tt><body>{}<p begin='1'>A</p>{}</body></tt>",
            "<div>".repeat(200),
            "</div>".repeat(200)
        );
        assert!(parse(&nested).is_empty());
        assert!(parse(&"x".repeat(MAX_INPUT + 1)).is_empty());
        assert_eq!(parse("<tt><!-- <div> --><body><p title='a > b' begin='0'><![CDATA[<test>]]></p></body></tt>")[0].text,"<test>");
    }
}
