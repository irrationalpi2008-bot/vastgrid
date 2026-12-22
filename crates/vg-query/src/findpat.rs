//! Excel Find & Replace patterns.
//!
//! Wildcards are always active: `*` matches any run of characters (including none), `?` exactly
//! one character, and `~*`, `~?`, `~~` match a literal `*`, `?`, `~` (any other `~` is literal).
//! Without "match entire cell contents" the pattern may match anywhere inside the text.
//! Case folding (when `match_case` is off) maps each character to the first character of its
//! Unicode lowercase form, with an ASCII fast path.
//!
//! Matches used for replacing are leftmost-longest (Excel's `*` is greedy) and never empty:
//! `a*` in `banana` covers `anana`. Successive matches do not overlap.
use aho_corasick::AhoCorasick;
use memchr::memmem;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok<T> {
    Lit(T),
    One,
    Any,
}

/// A matching unit: an ASCII byte or a `char`, with its case folding.
trait Unit: Copy + Eq {
    fn fold(self) -> Self;
}

impl Unit for u8 {
    #[inline]
    fn fold(self) -> u8 {
        self.to_ascii_lowercase()
    }
}

impl Unit for char {
    #[inline]
    fn fold(self) -> char {
        fold_char(self)
    }
}

/// Folds one character for case-insensitive matching (first char of its lowercase form).
fn fold_char(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// A compiled Excel Find & Replace pattern (see the module docs for the syntax).
#[derive(Clone, Debug)]
pub struct FindPattern {
    /// Tokens, literals folded when matching is case-insensitive.
    toks: Vec<Tok<char>>,
    /// The same tokens as bytes when every literal is ASCII.
    ascii: Option<Vec<Tok<u8>>>,
    /// Pattern without wildcards: its (folded) literal text.
    literal: Option<String>,
    finder: Option<memmem::Finder<'static>>,
    ac: Option<AhoCorasick>,
    match_case: bool,
    entire_cell: bool,
}

impl FindPattern {
    /// Compiles `pattern`. `match_case` makes matching case-sensitive; `entire_cell` requires the
    /// pattern to match the whole text instead of any part of it.
    pub fn new(pattern: &str, match_case: bool, entire_cell: bool) -> FindPattern {
        let mut toks: Vec<Tok<char>> = Vec::new();
        let mut it = pattern.chars().peekable();
        while let Some(c) = it.next() {
            let t = match c {
                '~' => match it.peek() {
                    Some(&n) if matches!(n, '?' | '*' | '~') => {
                        it.next();
                        Tok::Lit(n)
                    }
                    _ => Tok::Lit('~'),
                },
                '?' => Tok::One,
                '*' => Tok::Any,
                c => Tok::Lit(c),
            };
            let t = match t {
                Tok::Lit(c) if !match_case => Tok::Lit(fold_char(c)),
                t => t,
            };
            if t == Tok::Any && toks.last() == Some(&Tok::Any) {
                continue;
            }
            toks.push(t);
        }
        let ascii = toks
            .iter()
            .map(|t| match *t {
                Tok::Lit(c) if c.is_ascii() => Some(Tok::Lit(c as u8)),
                Tok::Lit(_) => None,
                Tok::One => Some(Tok::One),
                Tok::Any => Some(Tok::Any),
            })
            .collect::<Option<Vec<_>>>();
        let literal: Option<String> = toks
            .iter()
            .map(|t| match t {
                Tok::Lit(c) => Some(*c),
                _ => None,
            })
            .collect();
        let literal = literal.filter(|l| !l.is_empty());
        let finder = literal
            .as_ref()
            .filter(|_| match_case)
            .map(|l| memmem::Finder::new(l.as_bytes()).into_owned());
        let ac = literal
            .as_ref()
            .filter(|l| !match_case && l.is_ascii())
            .and_then(|l| {
                AhoCorasick::builder()
                    .ascii_case_insensitive(true)
                    .build([l.as_str()])
                    .ok()
            });
        FindPattern {
            toks,
            ascii,
            literal,
            finder,
            ac,
            match_case,
            entire_cell,
        }
    }

    /// True when the pattern can never match (it is empty).
    pub fn is_empty(&self) -> bool {
        self.toks.is_empty()
    }

    /// Whether `text` contains a match (or, with entire-cell matching, is one). Empty text never
    /// matches: blank cells are not found.
    pub fn is_match(&self, text: &str) -> bool {
        if text.is_empty() || self.toks.is_empty() {
            return false;
        }
        if let Some(lit) = &self.literal {
            if self.entire_cell {
                return if self.match_case {
                    text == lit
                } else if text.is_ascii() && lit.is_ascii() {
                    text.eq_ignore_ascii_case(lit)
                } else {
                    text.chars().map(fold_char).eq(lit.chars())
                };
            }
            if let Some(f) = &self.finder {
                return f.find(text.as_bytes()).is_some();
            }
            if let (Some(ac), true) = (&self.ac, text.is_ascii()) {
                return ac.is_match(text);
            }
        }
        let fold = !self.match_case;
        let open = !self.entire_cell;
        if text.is_ascii() {
            match &self.ascii {
                Some(t) => glob(t, text.as_bytes(), fold, open),
                // A non-ASCII literal never matches ASCII text.
                None => false,
            }
        } else {
            let chars: Vec<char> = text.chars().collect();
            glob(&self.toks, &chars, fold, open)
        }
    }

    /// Byte ranges of the successive non-overlapping matches in `text` (leftmost-longest, never
    /// empty). With entire-cell matching this is the whole text or nothing.
    pub fn spans(&self, text: &str) -> Vec<Range<usize>> {
        if !self.is_match(text) {
            return Vec::new();
        }
        if self.entire_cell {
            #[allow(clippy::single_range_in_vec_init)]
            return vec![0..text.len()];
        }
        if self.literal.is_some() {
            if let Some(f) = &self.finder {
                let n = f.needle().len();
                return f.find_iter(text.as_bytes()).map(|i| i..i + n).collect();
            }
            if let (Some(ac), true) = (&self.ac, text.is_ascii()) {
                return ac.find_iter(text).map(|m| m.start()..m.end()).collect();
            }
        }
        let fold = !self.match_case;
        if text.is_ascii() {
            match &self.ascii {
                Some(t) => all_spans(t, text.as_bytes(), fold),
                None => Vec::new(),
            }
        } else {
            let (offs, chars): (Vec<usize>, Vec<char>) = text.char_indices().unzip();
            let at = |i: usize| offs.get(i).copied().unwrap_or(text.len());
            all_spans(&self.toks, &chars, fold)
                .into_iter()
                .map(|r| at(r.start)..at(r.end))
                .collect()
        }
    }

    /// `text` with every match replaced by `with` (taken literally), or `None` when nothing
    /// matches. With entire-cell matching the whole text becomes `with`.
    pub fn replace(&self, text: &str, with: &str) -> Option<String> {
        let spans = self.spans(text);
        if spans.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(text.len() + with.len());
        let mut last = 0;
        for r in spans {
            out.push_str(&text[last..r.start]);
            out.push_str(with);
            last = r.end;
        }
        out.push_str(&text[last..]);
        Some(out)
    }
}

/// Whole-text glob match (iterative, single-star backtracking). `open` adds an implicit `*` at
/// both ends (substring search).
fn glob<T: Unit>(toks: &[Tok<T>], s: &[T], fold: bool, open: bool) -> bool {
    let get = |i: usize| -> Option<Tok<T>> {
        if open {
            if i == 0 {
                Some(Tok::Any)
            } else if i <= toks.len() {
                Some(toks[i - 1])
            } else if i == toks.len() + 1 {
                Some(Tok::Any)
            } else {
                None
            }
        } else {
            toks.get(i).copied()
        }
    };
    let n = if open { toks.len() + 2 } else { toks.len() };
    let (mut ti, mut ci) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ci < s.len() {
        let u = if fold { s[ci].fold() } else { s[ci] };
        match get(ti) {
            Some(Tok::Any) => {
                star = Some((ti, ci));
                ti += 1;
            }
            Some(Tok::One) => {
                ti += 1;
                ci += 1;
            }
            Some(Tok::Lit(l)) if l == u => {
                ti += 1;
                ci += 1;
            }
            _ => match star {
                Some((st, sc)) => {
                    ti = st + 1;
                    ci = sc + 1;
                    star = Some((st, sc + 1));
                }
                None => return false,
            },
        }
    }
    (ti..n).all(|i| get(i) == Some(Tok::Any))
}

const NONE: usize = usize::MAX;

/// Adds a thread in state `i` that started at `start` (and its `*` epsilon closure), keeping
/// the leftmost start per state.
fn add<T: Unit>(toks: &[Tok<T>], v: &mut [usize], mut i: usize, start: usize) {
    loop {
        if v[i] <= start {
            return;
        }
        v[i] = start;
        if i < toks.len() && toks[i] == Tok::Any {
            i += 1;
        } else {
            return;
        }
    }
}

/// Leftmost-longest non-empty match at or after `from` (NFA simulation, O(len * tokens)).
fn find_span<T: Unit>(
    toks: &[Tok<T>],
    s: &[T],
    from: usize,
    fold: bool,
    cur: &mut Vec<usize>,
    nxt: &mut Vec<usize>,
) -> Option<(usize, usize)> {
    let m = toks.len();
    cur.clear();
    cur.resize(m + 1, NONE);
    nxt.clear();
    nxt.resize(m + 1, NONE);
    let mut best: Option<(usize, usize)> = None;
    let mut pos = from;
    loop {
        if best.is_none() {
            add(toks, cur, 0, pos);
        }
        let s0 = cur[m];
        if s0 != NONE && s0 < pos {
            let better = match best {
                None => true,
                Some((bs, be)) => s0 < bs || (s0 == bs && pos > be),
            };
            if better {
                best = Some((s0, pos));
            }
        }
        if let Some((bs, _)) = best {
            for x in cur.iter_mut() {
                if *x != NONE && *x > bs {
                    *x = NONE;
                }
            }
        }
        if pos >= s.len() || (best.is_some() && cur.iter().all(|&x| x == NONE)) {
            break;
        }
        let u = if fold { s[pos].fold() } else { s[pos] };
        nxt.iter_mut().for_each(|x| *x = NONE);
        for i in 0..m {
            let st = cur[i];
            if st == NONE {
                continue;
            }
            match toks[i] {
                Tok::Any => add(toks, nxt, i, st),
                Tok::One => add(toks, nxt, i + 1, st),
                Tok::Lit(l) => {
                    if l == u {
                        add(toks, nxt, i + 1, st)
                    }
                }
            }
        }
        std::mem::swap(cur, nxt);
        pos += 1;
    }
    best
}

fn all_spans<T: Unit>(toks: &[Tok<T>], s: &[T], fold: bool) -> Vec<Range<usize>> {
    let (mut cur, mut nxt) = (Vec::new(), Vec::new());
    let mut out = Vec::new();
    let mut from = 0;
    while from < s.len() {
        match find_span(toks, s, from, fold, &mut cur, &mut nxt) {
            Some((a, b)) => {
                out.push(a..b);
                from = b;
            }
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Independent tokenizer + recursive matcher used as the oracle.
    fn naive_toks(p: &str, case: bool) -> Vec<Tok<char>> {
        let cs: Vec<char> = p.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < cs.len() {
            let c = cs[i];
            if c == '~' && i + 1 < cs.len() && "*?~".contains(cs[i + 1]) {
                out.push(Tok::Lit(cs[i + 1]));
                i += 2;
                continue;
            }
            out.push(match c {
                '*' => Tok::Any,
                '?' => Tok::One,
                c => Tok::Lit(c),
            });
            i += 1;
        }
        if !case {
            for t in &mut out {
                if let Tok::Lit(c) = t {
                    *c = fold_char(*c);
                }
            }
        }
        out
    }

    fn naive_full(p: &[Tok<char>], s: &[char], case: bool) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(Tok::Any) => (0..=s.len()).any(|k| naive_full(&p[1..], &s[k..], case)),
            Some(Tok::One) => !s.is_empty() && naive_full(&p[1..], &s[1..], case),
            Some(Tok::Lit(c)) => {
                !s.is_empty()
                    && (if case { s[0] } else { fold_char(s[0]) }) == *c
                    && naive_full(&p[1..], &s[1..], case)
            }
        }
    }

    fn naive_match(p: &str, s: &str, case: bool, entire: bool) -> bool {
        let t = naive_toks(p, case);
        let cs: Vec<char> = s.chars().collect();
        if t.is_empty() || cs.is_empty() {
            return false;
        }
        if entire {
            return naive_full(&t, &cs, case);
        }
        (0..cs.len()).any(|i| (i + 1..=cs.len()).any(|j| naive_full(&t, &cs[i..j], case)))
    }

    /// Leftmost-longest non-empty spans, in char indexes.
    fn naive_spans(p: &str, s: &str, case: bool) -> Vec<(usize, usize)> {
        let t = naive_toks(p, case);
        let cs: Vec<char> = s.chars().collect();
        let mut out = Vec::new();
        let mut from = 0;
        if t.is_empty() {
            return out;
        }
        while from < cs.len() {
            let found = (from..cs.len()).find_map(|i| {
                (i + 1..=cs.len())
                    .rev()
                    .find(|&j| naive_full(&t, &cs[i..j], case))
                    .map(|j| (i, j))
            });
            match found {
                Some((i, j)) => {
                    out.push((i, j));
                    from = j;
                }
                None => break,
            }
        }
        out
    }

    fn char_spans(s: &str, spans: Vec<Range<usize>>) -> Vec<(usize, usize)> {
        let idx = |b: usize| s[..b].chars().count();
        spans
            .into_iter()
            .map(|r| (idx(r.start), idx(r.end)))
            .collect()
    }

    #[test]
    fn basics() {
        let p = FindPattern::new("a*c", false, false);
        assert!(p.is_match("xABCx") && p.is_match("ac") && !p.is_match("ab"));
        assert!(FindPattern::new("a*c", false, true).is_match("abbc"));
        assert!(!FindPattern::new("a*c", false, true).is_match("abbcd"));
        assert!(FindPattern::new("~*", false, false).is_match("a*b"));
        assert!(!FindPattern::new("~*", false, false).is_match("ab"));
        assert!(FindPattern::new("~?", false, true).is_match("?"));
        assert!(FindPattern::new("~~", false, true).is_match("~"));
        assert!(FindPattern::new("~x", false, true).is_match("~x"));
        assert!(!FindPattern::new("", false, false).is_match("abc"));
        assert!(FindPattern::new("", false, false).is_empty());
        assert!(!FindPattern::new("*", false, false).is_match(""));
        assert!(FindPattern::new("Ab", true, false).is_match("xAb"));
        assert!(!FindPattern::new("Ab", true, false).is_match("xab"));
        assert!(FindPattern::new("ÄB", false, false).is_match("xäb"));
        assert!(FindPattern::new("é?", false, true).is_match("ÉX"));
    }

    #[test]
    fn replacing_is_leftmost_longest() {
        let r = |p: &str, t: &str, w: &str| FindPattern::new(p, false, false).replace(t, w);
        assert_eq!(r("a*", "banana", "X").as_deref(), Some("bX"));
        assert_eq!(r("an", "banana", "X").as_deref(), Some("bXXa"));
        assert_eq!(r("AN", "bAnAnA", "x").as_deref(), Some("bxxA"));
        assert_eq!(r("(*)", "a (b) c (d)", "").as_deref(), Some("a "));
        assert_eq!(r("?", "abc", "-").as_deref(), Some("---"));
        assert_eq!(r("*", "abc", "z").as_deref(), Some("z"));
        assert_eq!(r("é", "ÉtÉ", "e").as_deref(), Some("ete"));
        assert_eq!(r("q", "abc", "z"), None);
        let e = FindPattern::new("b", false, true);
        assert_eq!(e.replace("B", "zz").as_deref(), Some("zz"));
        assert_eq!(e.replace("ab", "zz"), None);
    }

    #[test]
    fn golden_cases() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testdata/query/find_wildcards.txt"
        );
        let text = std::fs::read_to_string(path).expect("golden file");
        let unescape = |s: &str| s.replace("\\t", "\t").replace("\\s", " ");
        let mut n = 0;
        for (ln, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            assert!(f.len() >= 5, "line {}: {line:?}", ln + 1);
            let (pat, txt, opts, want, rep) =
                (unescape(f[0]), unescape(f[1]), f[2], f[3], unescape(f[4]));
            let p = FindPattern::new(&pat, opts.contains('c'), opts.contains('e'));
            assert_eq!(
                p.is_match(&txt),
                want == "1",
                "line {}: {pat:?} in {txt:?}",
                ln + 1
            );
            let got = p.replace(&txt, "#").unwrap_or_else(|| "-".into());
            assert_eq!(got, rep, "line {}: replace {pat:?} in {txt:?}", ln + 1);
            n += 1;
        }
        assert!(n >= 30, "only {n} golden cases");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]
        #[test]
        fn matches_naive_oracle(
            p in "[ab*?~A.]{0,6}",
            s in "[abAB*?~.é]{0,10}",
            case in any::<bool>(),
            entire in any::<bool>(),
        ) {
            let fp = FindPattern::new(&p, case, entire);
            prop_assert_eq!(fp.is_match(&s), naive_match(&p, &s, case, entire));
            if !entire {
                prop_assert_eq!(char_spans(&s, fp.spans(&s)), naive_spans(&p, &s, case));
            }
        }

        #[test]
        fn ascii_and_unicode_paths_agree(p in "[ab*?]{1,5}", s in "[abAB]{0,10}") {
            // Appending a non-ASCII char forces the char path; the verdict on the ASCII prefix
            // must be the same as on the byte path for entire-cell matches ending before it.
            let fp = FindPattern::new(&p, false, false);
            let u = format!("{s}é");
            if fp.is_match(&s) {
                prop_assert!(fp.is_match(&u));
            }
            prop_assert_eq!(char_spans(&s, fp.spans(&s)), naive_spans(&p, &s, false));
        }
    }
}
