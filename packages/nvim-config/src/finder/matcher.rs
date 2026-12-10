//! 候補をクエリで絞り込み、スコア順に並べる。Neovim APIは使わないので、別スレッドで動かせる。

use std::cmp::Reverse;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use unicode_segmentation::UnicodeSegmentation;

/// 中断を確かめる間隔（候補の数）。
const CHECK_EVERY: usize = 1024;

/// 絞り込みの対象。
pub trait Candidate {
    /// 照合し、表示する文字列。
    fn text(&self) -> &str;
    /// スコアに足す値。同じ程度の一致なら、大きいものを先に並べる。
    fn bonus(&self) -> u32 {
        0
    }
}

impl Candidate for String {
    fn text(&self) -> &str {
        self
    }
}

/// 表示する1件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// 候補の位置。
    pub index: usize,
    /// 一致した部分のbyte範囲（`start..end`）。昇順で重ならない。
    pub ranges: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
    /// スコアの高い順に、最大`limit`件。
    pub hits: Vec<Hit>,
    /// 一致した候補の総数。
    pub matched: usize,
}

/// `query`に一致する候補を、スコア（`bonus`を含む）の高い順（同点なら短い順、元の順）に
/// 最大`limit`件返す。
/// クエリはfzfと同じ書き方（空白区切りのAND、`^`・`$`・`!`・`'`）で、大文字を含むときだけ
/// 大文字小文字を区別する。`cancelled`がtrueを返したら途中でやめて`None`を返す。
pub fn rank<T: Candidate>(
    items: &[T],
    query: &str,
    limit: usize,
    cancelled: impl Fn() -> bool,
) -> Option<Ranked> {
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    if pattern.atoms.is_empty() {
        let hits = (0..items.len().min(limit))
            .map(|index| Hit {
                index,
                ranges: Vec::new(),
            })
            .collect();
        return Some(Ranked {
            hits,
            matched: items.len(),
        });
    }

    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let mut buf = Vec::new();
    let mut scored = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index % CHECK_EVERY == 0 && cancelled() {
            return None;
        }
        if let Some(score) = pattern.score(Utf32Str::new(item.text(), &mut buf), &mut matcher) {
            scored.push((score.saturating_add(item.bonus()), index));
        }
    }
    let matched = scored.len();

    let key = |&(score, index): &(u32, usize)| (Reverse(score), items[index].text().len(), index);
    if scored.len() > limit {
        scored.select_nth_unstable_by_key(limit, key);
        scored.truncate(limit);
    }
    scored.sort_unstable_by_key(key);

    let mut indices = Vec::new();
    let hits = scored
        .into_iter()
        .map(|(_, index)| {
            let item = items[index].text();
            indices.clear();
            pattern.indices(Utf32Str::new(item, &mut buf), &mut matcher, &mut indices);
            indices.sort_unstable();
            indices.dedup();
            Hit {
                index,
                ranges: byte_ranges(item, &indices),
            }
        })
        .collect();
    Some(Ranked { hits, matched })
}

/// `Utf32Str`での位置（ASCIIならbyte、それ以外はgrapheme）を、連続をまとめたbyte範囲に変える。
fn byte_ranges(item: &str, indices: &[u32]) -> Vec<(usize, usize)> {
    // `Utf32Str::new`と同じ判定で、どちらの単位で数えたかを決める。
    let graphemes: Vec<(usize, &str)> = item.grapheme_indices(true).collect();
    let by_byte = item.is_ascii()
        || graphemes
            .iter()
            .all(|(_, g)| g.chars().next().is_some_and(|c| c.is_ascii()));

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &i in indices {
        let i = i as usize;
        let span = if by_byte {
            // ASCIIでない文字の途中を指さないよう、文字の境界まで広げる。
            (i < item.len()).then(|| {
                let start = (0..=i).rev().find(|&b| item.is_char_boundary(b));
                let end = (i + 1..=item.len()).find(|&b| item.is_char_boundary(b));
                (start.unwrap_or(0), end.unwrap_or(item.len()))
            })
        } else {
            graphemes.get(i).map(|&(start, g)| (start, start + g.len()))
        };
        let Some((start, end)) = span else {
            continue;
        };
        match ranges.last_mut() {
            Some(last) if last.1 >= start => last.1 = last.1.max(end),
            _ => ranges.push((start, end)),
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn names<'a>(items: &'a [String], ranked: &Ranked) -> Vec<&'a str> {
        ranked
            .hits
            .iter()
            .map(|h| items[h.index].as_str())
            .collect()
    }

    #[test]
    fn empty_query_keeps_order_up_to_limit() {
        let items = items(&["b", "a", "c"]);
        let ranked = rank(&items, "  ", 2, || false).unwrap();
        assert_eq!(names(&items, &ranked), ["b", "a"]);
        assert_eq!(ranked.matched, 3);
        assert!(ranked.hits.iter().all(|h| h.ranges.is_empty()));
    }

    #[test]
    fn ranks_better_matches_first_and_counts_all_matches() {
        let items = items(&[
            "src/finder/matcher.rs",
            "docs/manual.md",
            "src/main.rs",
            "README.md",
        ]);
        let ranked = rank(&items, "main", 10, || false).unwrap();
        assert_eq!(names(&items, &ranked)[0], "src/main.rs");
        assert!(!names(&items, &ranked).contains(&"README.md"));
        assert_eq!(ranked.matched, ranked.hits.len());

        let top = rank(&items, "m", 1, || false).unwrap();
        assert_eq!(top.hits.len(), 1);
        assert_eq!(top.matched, 4);
    }

    #[test]
    fn smartcase_and_fzf_syntax() {
        let items = items(&["Cargo.toml", "cargo.lock", "src/lib.rs"]);
        let lower = rank(&items, "cargo", 10, || false).unwrap();
        assert_eq!(lower.matched, 2);
        let upper = rank(&items, "Cargo", 10, || false).unwrap();
        assert_eq!(names(&items, &upper), ["Cargo.toml"]);
        let not = rank(&items, "!cargo", 10, || false).unwrap();
        assert_eq!(names(&items, &not), ["src/lib.rs"]);
        let suffix = rank(&items, ".rs$", 10, || false).unwrap();
        assert_eq!(names(&items, &suffix), ["src/lib.rs"]);
    }

    #[test]
    fn ranges_are_byte_offsets_of_matched_text() {
        let items = items(&["src/lib.rs", "日本語/設定.lua"]);
        let ranked = rank(&items, "lib", 10, || false).unwrap();
        assert_eq!(ranked.hits[0].ranges, [(4, 7)]);

        let ranked = rank(&items, "設定", 10, || false).unwrap();
        let hit = &ranked.hits[0];
        let item = &items[hit.index];
        let matched: String = hit.ranges.iter().map(|&(s, e)| &item[s..e]).collect();
        assert_eq!(matched, "設定");
    }

    #[test]
    fn byte_ranges_merges_neighbors_and_skips_out_of_range() {
        assert_eq!(byte_ranges("abcdef", &[0, 1, 3, 9]), [(0, 2), (3, 4)]);
        assert_eq!(byte_ranges("aé", &[1]), [(1, 3)]);
    }

    #[test]
    fn bonus_lifts_equal_matches() {
        struct Boosted(String, u32);
        impl Candidate for Boosted {
            fn text(&self) -> &str {
                &self.0
            }
            fn bonus(&self) -> u32 {
                self.1
            }
        }
        let items = [
            Boosted("a/main.rs".into(), 0),
            Boosted("b/main.rs".into(), 10),
        ];
        let ranked = rank(&items, "main", 10, || false).unwrap();
        assert_eq!(ranked.hits[0].index, 1);
    }

    #[test]
    fn cancel_stops_without_result() {
        let items = items(&["a"; 10]);
        assert_eq!(rank(&items, "a", 10, || true), None);
    }
}
