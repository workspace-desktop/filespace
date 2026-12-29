//! Filename transformations use original UTF-8 byte ranges throughout. This lets the
//! painter skip a hidden match without moving the highlight onto unrelated text.
use crate::config::LongNames;
use std::collections::{HashMap, VecDeque};
use unicode_bidi::{BidiClass, bidi_class};
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn stem_end(name: &str) -> usize {
    let Some(dot) = name.rfind('.').filter(|&i| i > 0) else {
        return name.len();
    };
    if name.is_ascii() {
        return dot;
    }
    // A Unicode Prepend character may bind to the dot itself.
    name.grapheme_indices(true)
        .take_while(|(i, _)| *i <= dot)
        .last()
        .map_or(dot, |(i, _)| i)
}

fn rtl(name: &str) -> bool {
    use BidiClass::*;
    !name.is_ascii()
        && name
            .chars()
            .any(|c| matches!(bidi_class(c), R | AL | AN | RLE | RLO | RLI))
}

fn separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '_' | '.' | ']' | ')')
}

/// Snap before a partially shared number, including its leading zeroes. A fully shared
/// stem (e.g. alternate formats of one recording) has no distinguishing stem to reveal.
fn snap(name: &str, stem: usize, common: usize, minimum: usize) -> usize {
    if common == 0 || common < minimum || common >= stem || rtl(name) {
        return 0;
    }
    if name.is_ascii() && !name.as_bytes().contains(&b'\r') {
        let bytes = name.as_bytes();
        let boundary = (1..=common)
            .rev()
            .find(|&i| {
                let (a, b) = (bytes[i - 1], bytes[i]);
                separator(char::from(a))
                    || (a.is_ascii_alphabetic() && b.is_ascii_digit())
                    || (a.is_ascii_digit() && b.is_ascii_alphabetic())
            })
            .unwrap_or_else(|| {
                if bytes[common].is_ascii_digit() || bytes[common - 1].is_ascii_digit() {
                    0
                } else {
                    common
                }
            });
        return if boundary >= minimum { boundary } else { 0 };
    }
    let mut boundary = 0;
    let mut previous = ' ';
    let mut end = 0;
    let mut boundary_count = 0;
    for (count, (i, g)) in name.grapheme_indices(true).enumerate() {
        if i > common {
            break;
        }
        let c = g.chars().next().unwrap();
        if separator(previous)
            || (previous.is_alphabetic() && c.is_numeric())
            || (previous.is_numeric() && c.is_alphabetic())
        {
            boundary = i;
            boundary_count = count;
        }
        // Never elide the leading digits of a run whose next digit distinguishes the file.
        if i + g.len() > common {
            if boundary == 0 && !c.is_numeric() && !previous.is_numeric() {
                boundary = end;
                boundary_count = count;
            }
            break;
        }
        previous = c;
        end = i + g.len();
    }
    if boundary_count >= minimum {
        boundary
    } else {
        0
    }
}

#[derive(Clone, Copy)]
pub(super) struct Name<'a> {
    pub text: &'a str,
    pub stem: usize,
}

// MSD byte radix sort. One pass over each shared byte, then a bounded comparison sort
// for small buckets. The end-of-string sentinel sorts before every byte.
fn radix_sort<'a>(names: &mut [Name<'a>], scratch: &mut [Name<'a>], mut depth: usize) {
    if names.len() <= 32 {
        names.sort_unstable_by(|a, b| a.text.as_bytes()[depth..].cmp(&b.text.as_bytes()[depth..]));
        return;
    }
    let bucket = |n: Name<'_>, d| n.text.as_bytes().get(d).map_or(0, |&b| usize::from(b) + 1);
    loop {
        let first = bucket(names[0], depth);
        if names.iter().skip(1).all(|n| bucket(*n, depth) == first) {
            if first == 0 {
                return;
            }
            depth += 1;
            continue;
        }
        let mut ends = [0; 257];
        for &n in names.iter() {
            ends[bucket(n, depth)] += 1;
        }
        let mut start = 0;
        for end in &mut ends {
            let count = *end;
            *end = start;
            start += count;
        }
        for &n in names.iter() {
            let end = &mut ends[bucket(n, depth)];
            scratch[*end] = n;
            *end += 1;
        }
        names.copy_from_slice(scratch);
        for span in ends.windows(2) {
            let range = span[0]..span[1];
            if range.len() > 1 {
                radix_sort(&mut names[range.clone()], &mut scratch[range], depth + 1);
            }
        }
        return;
    }
}

pub(super) type Prefixes = HashMap<Box<str>, usize>;

/// In lexical order the LCP of an N-name window equals the LCP of its two ends.
/// Each name is an endpoint at most twice. A sliding maximum over windows covering
/// each position then gives that name's longest qualifying (possibly nested) prefix.
pub(super) fn prefixes(mut names: Vec<Name<'_>>, n: usize, minimum: usize) -> Prefixes {
    let n = n.max(2);
    let mut result = Prefixes::new();
    if names.len() < n {
        return result;
    }
    let mut scratch = names.clone();
    radix_sort(&mut names, &mut scratch, 0);
    let mut windows: VecDeque<(usize, usize)> = VecDeque::new();
    for (i, &name) in names.iter().enumerate() {
        if windows.front().is_some_and(|&(end, _)| end < i) {
            windows.pop_front();
        }
        if i <= names.len() - n {
            let end = i + (n - 1);
            let common = name
                .text
                .bytes()
                .zip(names[end].text.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            while windows.back().is_some_and(|&(_, len)| len <= common) {
                windows.pop_back();
            }
            windows.push_back((end, common));
        }
        let len = snap(name.text, name.stem, windows[0].1, minimum);
        if len != 0 {
            result.insert(name.text.into(), len);
        }
    }
    result
}

/// Up to two disjoint runs replaced by ellipses (shared beginning and general cut).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Cuts {
    shared: (usize, usize),
    general: (usize, usize),
    empty: bool,
}

impl Cuts {
    pub fn changed(self) -> bool {
        self != Self::default()
    }

    pub fn parts<'a>(self, name: &'a str, mut visit: impl FnMut(Option<usize>, &'a str)) {
        if self.empty {
            return;
        }
        let mut start = 0;
        for (a, b) in [self.shared, self.general] {
            if a == b {
                continue;
            }
            visit(Some(start), &name[start..a]);
            visit(None, "…");
            start = b;
        }
        visit(Some(start), &name[start..]);
    }

    pub fn text(self, name: &str) -> String {
        let mut text = String::with_capacity(name.len());
        self.parts(name, |_, part| text.push_str(part));
        text
    }
}

fn stub(prefix: &str, side: usize) -> (usize, usize) {
    // Keep the bracket and the punctuation separating the prefix from the title.
    let gs: Vec<_> = prefix.grapheme_indices(true).collect();
    let left = gs
        .iter()
        .take_while(|(_, g)| matches!(*g, "[" | "("))
        .count()
        + side;
    let mut end = gs.len();
    let trailing_separator = |g: &str| g.chars().all(separator);
    while end > 0 && trailing_separator(gs[end - 1].1) {
        end -= 1;
    }
    if gs[end..].iter().any(|(_, g)| matches!(*g, "]" | ")")) {
        while end > 0 && gs[end - 1].1.chars().all(char::is_numeric) {
            end -= 1;
        }
        while end > 0 && trailing_separator(gs[end - 1].1) {
            end -= 1;
        }
    }
    let right = end.saturating_sub(side);
    if right > left + 1 {
        (gs[left].0, gs[right].0)
    } else {
        (0, 0)
    }
}

/// The predicate measures an actual one- or multi-row label. Binary search retains the
/// title text within that budget without measuring every grapheme.
pub(super) fn fit(
    name: &str,
    stem: usize,
    prefix: usize,
    mode: LongNames,
    mut fits: impl FnMut(&str) -> bool,
) -> Cuts {
    let mut cuts = Cuts::default();
    if fits(name) {
        return cuts;
    }
    let edges: Vec<_> = name
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain([name.len()])
        .collect();
    let mut start = 0;
    if prefix > 0 {
        cuts.shared = stub(&name[..prefix], 2);
        if cuts.shared.0 != cuts.shared.1 {
            start = edges.binary_search(&prefix).unwrap();
            if fits(&cuts.text(name)) {
                let longer = Cuts {
                    shared: stub(&name[..prefix], 3),
                    ..cuts
                };
                if longer.shared != (0, 0) && fits(&longer.text(name)) {
                    return longer;
                }
                return cuts;
            }
        }
    }
    let middle = mode == LongNames::CutMiddle || start > 0;
    let last = edges.len() - 1;
    // A dot with a combining predecessor (e.g. Prepend + '.') needn't start a cluster.
    let stem = edges.partition_point(|&i| i < stem).min(last);
    let ext = if middle { last - stem } else { 0 };
    let digits = name[edges[start]..edges[stem]]
        .graphemes(true)
        .take_while(|g| g.chars().next().is_some_and(char::is_numeric))
        .count();
    // In a narrow column a stub should still leave a recognizable piece of the title.
    // Reserve four graphemes, or the complete leading run of digits if it is longer.
    if start > 0 {
        cuts.general = (edges[(start + digits.max(4)).min(stem)], edges[stem]);
        if !fits(&cuts.text(name)) {
            cuts = Cuts {
                shared: (0, prefix),
                ..Default::default()
            };
            if fits(&cuts.text(name)) {
                return cuts;
            }
        }
    }
    let make = |keep: usize| {
        let tail = if middle {
            keep.min(ext)
                + if mode == LongNames::CutMiddle {
                    keep.saturating_sub(ext + digits) / 3
                } else {
                    0
                }
        } else {
            0
        };
        let mut result = Cuts {
            general: (edges[start + keep - tail], edges[last - tail]),
            ..cuts
        };
        if result.shared.1 == result.general.0 && result.shared.1 > 0 {
            result.shared.1 = result.general.1;
            result.general = (0, 0);
        }
        result
    };
    if !fits("…") {
        return Cuts {
            empty: true,
            ..Default::default()
        };
    }
    // With a shared stub removed entirely, an initial ellipsis can still consume the
    // last available space. Falling back to a general cut keeps the extension visible.
    if start > 0 && !fits(&make(ext).text(name)) {
        return fit(name, edges[stem], 0, LongNames::CutMiddle, fits);
    }
    let mut lo = 0;
    let mut hi = last.saturating_sub(start + 1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(&make(mid).text(name)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    make(lo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_time::Work;
    use LongNames::*;
    use std::time::Duration;

    fn index(names: &[&str], n: usize, minimum: usize) -> Prefixes {
        prefixes(
            names
                .iter()
                .map(|&text| Name {
                    text,
                    stem: stem_end(text),
                })
                .collect(),
            n,
            minimum,
        )
    }

    fn label(name: &str, prefix: &str, width: usize, mode: LongNames) -> String {
        fit(name, stem_end(name), prefix.len(), mode, |s| {
            s.graphemes(true).count() <= width
        })
        .text(name)
    }

    #[test]
    fn longest_nested_group_and_boundary() {
        let names = [
            "Amiga music - Towers.mp3",
            "Amiga music - Torch.mp3",
            "Amiga music - Tonic.mp3",
            "Amiga sketches - Rays.wav",
        ];
        let groups = index(&names, 3, 5);
        for name in &names[..3] {
            assert_eq!(&name[..groups[*name]], "Amiga music - ");
        }
        assert_eq!(&names[3][..groups[names[3]]], "Amiga ");
        for prefix in [
            "sound-scape-",
            "set_name_",
            "many.parts.",
            "field [mix] ",
            "fold(take)",
            "SeriesTitle",
        ] {
            let name = format!("{prefix}01.wav");
            assert_eq!(
                snap(&name, stem_end(&name), prefix.len() + 1, 2),
                prefix.len()
            );
        }
    }

    #[test]
    fn thresholds_number_runs_and_extensions() {
        for names in [
            &[][..],
            &["x"],
            &["a", "b", "c"],
            &["Amiga music - Green", "Amiga music - Red"],
            &["Track 01", "Track 02", "Track 03"],
            &["IMG_0001.jpg", "IMG_0002.jpg", "IMG_0003.jpg"],
            &["A long title.ogg", "A long title.mp3", "A long title.wav"],
        ] {
            assert!(index(names, 3, 8).is_empty(), "{names:?}");
        }
        let names = [
            "Field recording 0001 distant gull.wav",
            "Field recording 0002 silver tide.wav",
            "Field recording 0003 lunar bell.wav",
        ];
        for (name, end) in index(&names, 3, 8) {
            assert_eq!(&name[..end], "Field recording ");
        }
        assert!(label(names[0], "Field recording ", 14, CutEnd).contains("0001"));
        assert_eq!(stem_end(".hidden"), 7);
    }

    #[test]
    fn compact_and_roomier_stubs() {
        let name = "[Great Giana demo 2] Go Race.mp3";
        let prefix = "[Great Giana demo 2] ";
        let names = [
            name,
            "[Great Giana demo 2] Sun Maze.mp3",
            "[Great Giana demo 2] Cloud.mp3",
        ];
        assert_eq!(index(&names, 3, 8)[name], prefix.len());
        assert_eq!(label(name, prefix, 21, CutEnd), "[Gr…mo 2] Go Race.mp3");
        assert_eq!(label(name, prefix, 27, CutEnd), "[Gre…emo 2] Go Race.mp3");
        assert_eq!(label(name, prefix, 40, CutMiddle), name);
    }

    #[test]
    fn keep_visible_title_and_extension_with_general_rule() {
        let name = "Amiga music - Tidal lantern take 2.mp3";
        assert_eq!(label(name, "", 18, CutEnd), "Amiga music - Tid…");
        assert_eq!(label(name, "", 18, CutMiddle), "Amiga mus…ke 2.mp3");
        assert_eq!(
            label(name, "Amiga music - ", 21, CutEnd),
            "Am…ic - Tidal la….mp3"
        );
        let text = label(name, "Amiga music - ", 22, CutMiddle);
        assert!(
            text.starts_with("Am…ic - Tidal") && text.ends_with("2.mp3"),
            "{text}"
        );
        for width in 0..name.len() {
            for mode in [CutEnd, CutMiddle] {
                for prefix in ["", "Amiga music - "] {
                    let text = label(name, prefix, width, mode);
                    assert!(text.graphemes(true).count() <= width, "{width}: {text}");
                    if width >= 5 && (mode == CutMiddle || !prefix.is_empty()) {
                        assert!(text.ends_with(".mp3"), "{width}: {text}");
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_column_spends_space_on_title() {
        let name = "[Copper Finch demo 2] Arctic Bell.mp3";
        assert_eq!(
            label(name, "[Copper Finch demo 2] ", 16, CutEnd),
            "…Arctic Bell.mp3"
        );
        let text = label(
            "Amiga music - Amber Causeway (lantern room take).mp3",
            "Amiga music - ",
            15,
            CutEnd,
        );
        assert!(text.contains("Amber"), "{text}");
    }

    #[test]
    fn grapheme_edges_and_rtl_fallback() {
        for name in [
            "Cafe\u{301} mix 👩🏽‍🚀 dawn.wav",
            "[e\u{301}chos] 森の静かな朝.ogg",
            "日本語_日本語_青い空.png",
            "X🇩🇪🇫🇷👨‍👩‍👧‍👦.txt",
            "North שלום 014.txt",
            "شريط 004.ogg",
        ] {
            let boundaries: Vec<_> = name
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .chain([name.len()])
                .collect();
            for common in 0..name.len() {
                let prefix = snap(name, stem_end(name), common, 2);
                assert!(boundaries.contains(&prefix));
                if rtl(name) {
                    assert_eq!(prefix, 0);
                }
                for width in 1..16 {
                    let cuts = fit(name, stem_end(name), prefix, CutMiddle, |s| {
                        s.graphemes(true).count() <= width
                    });
                    cuts.parts(name, |offset, part| {
                        if let Some(i) = offset {
                            assert!(
                                boundaries.contains(&i) && boundaries.contains(&(i + part.len()))
                            );
                        }
                    });
                }
            }
        }
    }

    #[test]
    fn twenty_thousand_names() {
        let names: Vec<_> = (0..20_000)
            .map(|i| {
                let k = (i * 7919) % 20_000;
                format!(
                    "[Studio archive {:02}] Field recording {:05} moon.wav",
                    k % 97,
                    k
                )
            })
            .collect();
        let start = Work::now();
        let groups = index(&names.iter().map(String::as_str).collect::<Vec<_>>(), 3, 8);
        let elapsed = start.elapsed();
        assert_eq!(groups.len(), names.len());
        eprintln!("20,000 names, cold prefix index: {elapsed:?}");
        // Allow slow debug CI runners; measure optimized builds separately.
        assert!(elapsed < Duration::from_secs(2));
    }
}
