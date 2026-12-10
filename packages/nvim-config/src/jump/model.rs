//! ジャンプ先の検索・並び替え・ラベルの割り当て。Neovimに依存しない。

/// ラベルに使う文字。押しやすい順に並べ、近い一致から割り当てる。
pub const LABELS: &str = "asdfghjklqwertyuiopzxcvbnm";

/// バッファ内の位置。`line`は1始まり、`col`は0始まりのbyte位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub line: usize,
    pub col: usize,
}

/// `lines`（行番号と内容）から`pattern`に一致する位置を、重ならないように左から探す。
///
/// 大文字を含むpatternは大文字小文字を区別し、それ以外は区別しない（smartcase）。
pub fn find_matches<'a>(
    lines: impl IntoIterator<Item = (usize, &'a str)>,
    pattern: &[char],
) -> Vec<Position> {
    if pattern.is_empty() {
        return Vec::new();
    }
    let case_sensitive = pattern.iter().any(|c| c.is_uppercase());
    let same = |a: char, b: char| {
        if case_sensitive {
            a == b
        } else {
            a == b || a.to_lowercase().eq(b.to_lowercase())
        }
    };

    let mut matches = Vec::new();
    for (line, text) in lines {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut i = 0;
        while i + pattern.len() <= chars.len() {
            let hit = chars[i..i + pattern.len()]
                .iter()
                .zip(pattern)
                .all(|(&(_, a), &b)| same(a, b));
            if hit {
                matches.push(Position {
                    line,
                    col: chars[i].0,
                });
                i += pattern.len();
            } else {
                i += 1;
            }
        }
    }
    matches
}

/// カーソルに近い順（行の差、次に列の差）に並べる。同じ距離なら上・左を先にする。
pub fn sort_by_distance(matches: &mut [Position], cursor: Position) {
    matches.sort_by_key(|p| {
        (
            p.line.abs_diff(cursor.line),
            p.col.abs_diff(cursor.col),
            p.line,
            p.col,
        )
    });
}

/// `count`件の一致にラベルを割り当てる。どのラベルも別のラベルの接頭辞にならない。
///
/// ラベル文字の数以下なら1文字だけを使う。超える場合は後ろの文字を2文字ラベルの
/// 1文字目に回し、近い一致ほど1文字で選べるようにする。割り当てきれない分は返さない。
pub fn assign_labels(count: usize, labels: &[char]) -> Vec<Vec<char>> {
    let k = labels.len();
    if count <= k {
        return labels[..count].iter().map(|&c| vec![c]).collect();
    }
    let prefixes = (1..=k).find(|&p| (k - p) + p * k >= count).unwrap_or(k);
    let (singles, prefix_chars) = labels.split_at(k - prefixes);
    singles
        .iter()
        .map(|&c| vec![c])
        .chain(
            prefix_chars
                .iter()
                .flat_map(|&p| labels.iter().map(move |&c| vec![p, c])),
        )
        .take(count)
        .collect()
}

/// ラベルの入力に対する結果。
#[derive(Debug, PartialEq, Eq)]
pub enum Selection {
    /// ラベルを打ち終え、移動先が1つに決まった。
    Jump(Position),
    /// 続きの入力を待つ。残った候補の添字。
    Narrowed(Vec<usize>),
    /// どのラベルにも当たらない。
    None,
}

/// これまでに打った`typed`で候補を絞る。
pub fn select(targets: &[(Position, Vec<char>)], typed: &[char]) -> Selection {
    let remaining: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, (_, label))| label.starts_with(typed))
        .map(|(i, _)| i)
        .collect();
    match remaining.as_slice() {
        [] => Selection::None,
        [only] if targets[*only].1.len() == typed.len() => Selection::Jump(targets[*only].0),
        _ => Selection::Narrowed(remaining),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(line: usize, col: usize) -> Position {
        Position { line, col }
    }

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn finds_matches_without_overlap() {
        let lines = [(1, "aaa ab"), (2, "xab")];
        assert_eq!(
            find_matches(lines, &chars("aa")),
            vec![pos(1, 0)],
            "重なる一致は数えない"
        );
        assert_eq!(
            find_matches(lines, &chars("ab")),
            vec![pos(1, 4), pos(2, 1)]
        );
    }

    #[test]
    fn lowercase_pattern_ignores_case_and_uppercase_respects_it() {
        let lines = [(3, "Fn fn FN")];
        assert_eq!(
            find_matches(lines, &chars("fn")),
            vec![pos(3, 0), pos(3, 3), pos(3, 6)]
        );
        assert_eq!(find_matches(lines, &chars("Fn")), vec![pos(3, 0)]);
    }

    #[test]
    fn columns_are_byte_offsets_for_multibyte_text() {
        let lines = [(1, "日本語の本文")];
        assert_eq!(find_matches(lines, &chars("本文")), vec![pos(1, 12)]);
    }

    #[test]
    fn empty_pattern_has_no_matches() {
        assert!(find_matches([(1, "abc")], &[]).is_empty());
    }

    #[test]
    fn sorts_nearest_line_then_nearest_column() {
        let mut matches = vec![pos(1, 0), pos(5, 40), pos(5, 2), pos(6, 10), pos(4, 10)];
        sort_by_distance(&mut matches, pos(5, 10));
        assert_eq!(
            matches,
            vec![pos(5, 2), pos(5, 40), pos(4, 10), pos(6, 10), pos(1, 0)]
        );
    }

    #[test]
    fn uses_single_char_labels_when_they_suffice() {
        let labels = chars("abc");
        assert_eq!(
            assign_labels(3, &labels),
            vec![vec!['a'], vec!['b'], vec!['c']]
        );
    }

    #[test]
    fn overflow_uses_prefix_free_two_char_labels() {
        let labels = chars("abc");
        let assigned = assign_labels(5, &labels);
        assert_eq!(
            assigned,
            vec![
                vec!['a'],
                vec!['b'],
                vec!['c', 'a'],
                vec!['c', 'b'],
                vec!['c', 'c']
            ]
        );

        let full = assign_labels(LABELS.len() * 3, &chars(LABELS));
        assert_eq!(full.len(), LABELS.len() * 3);
        for (i, a) in full.iter().enumerate() {
            for (j, b) in full.iter().enumerate() {
                assert!(
                    i == j || !b.starts_with(a),
                    "{a:?}が{b:?}の接頭辞になっている"
                );
            }
        }
    }

    #[test]
    fn drops_matches_beyond_label_capacity() {
        let labels = chars("ab");
        assert_eq!(assign_labels(10, &labels).len(), 4);
    }

    #[test]
    fn selection_jumps_only_after_full_label() {
        let targets = vec![
            (pos(1, 0), vec!['a']),
            (pos(2, 0), vec!['c', 'a']),
            (pos(3, 0), vec!['c', 'b']),
        ];
        assert_eq!(select(&targets, &['a']), Selection::Jump(pos(1, 0)));
        assert_eq!(select(&targets, &['c']), Selection::Narrowed(vec![1, 2]));
        assert_eq!(select(&targets, &['c', 'b']), Selection::Jump(pos(3, 0)));
        assert_eq!(select(&targets, &['x']), Selection::None);
    }
}
