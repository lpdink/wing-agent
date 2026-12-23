use std::{collections::BTreeSet, fmt::Write, ops::Range, sync::LazyLock};

use regex::Regex;

use super::{
    request::SUMMARY_LIMIT,
    unicode15::{ALNUM, ALPHA, CASE_FOLD, LOWER, NUMERIC, PROPERTIES, SPACE, TITLE, UPPER},
};

const TERM_LIMIT: usize = 32;
static HAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}\u{f900}-\u{faff}\u{20000}-\u{2ee5f}\u{2f800}-\u{2fa1f}\u{30000}-\u{323af}]+").unwrap()
});
static SYMBOL: LazyLock<Regex> = LazyLock::new(|| {
    let mut word = String::from("[_");
    for &(start, end, flags) in PROPERTIES {
        if flags & ALNUM != 0 {
            write!(word, "\\u{{{start:x}}}-\\u{{{end:x}}}").unwrap();
        }
    }
    word.push(']');
    Regex::new(&format!(
        r"(?:\.\.?/|/|--?)?\.?{word}+(?:(?:/\.?|[.-]|::){word}+)*(?:\+\+|#)?"
    ))
    .unwrap()
});

fn flags(c: char) -> u8 {
    let code = u32::from(c);
    let index = PROPERTIES.partition_point(|&(_, end, _)| end < code);
    PROPERTIES
        .get(index)
        .filter(|&&(start, _, _)| start <= code)
        .map_or(0, |&(_, _, flags)| flags)
}

pub(super) fn space(c: char) -> bool {
    flags(c) & SPACE != 0
}

fn token(text: &str) -> String {
    if text.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return format!("a{}", text.to_ascii_lowercase());
    }
    let mut folded = String::with_capacity(text.len());
    for c in text.chars() {
        match CASE_FOLD.binary_search_by_key(&c, |&(c, _)| c) {
            Ok(index) => folded.push_str(CASE_FOLD[index].1),
            Err(_) => folded.push(c),
        }
    }
    if folded.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return format!("a{folded}");
    }
    let mut encoded = String::with_capacity(1 + folded.len() * 2);
    encoded.push('u');
    for b in folded.bytes() {
        write!(encoded, "{b:02x}").unwrap();
    }
    encoded
}

struct Term {
    value: String,
    bytes: Range<usize>,
}

impl Term {
    fn new(text: &str, bytes: Range<usize>) -> Self {
        Self {
            value: token(&text[bytes.clone()]),
            bytes,
        }
    }
}

struct Atom {
    words: Vec<Term>,
    original: Option<Term>,
    punctuated: bool,
}

impl Atom {
    fn is_code(&self) -> bool {
        self.punctuated || self.words.len() > 1
    }
}

fn component(text: &str, bytes: Range<usize>, words: &mut Vec<Term>) {
    let input = &text[bytes.clone()];
    if input.chars().all(|c| flags(c) & ALPHA != 0)
        && input.chars().any(|c| flags(c) & LOWER != 0)
        && input.chars().all(|c| flags(c) & (UPPER | TITLE) == 0)
    {
        words.push(Term::new(text, bytes));
        return;
    }
    let mut chars = input
        .char_indices()
        .map(|(pos, c)| (pos, flags(c)))
        .peekable();
    let Some((mut start, mut previous)) = chars.next() else {
        return;
    };
    while let Some((pos, current)) = chars.next() {
        let next = chars.peek().map_or(0, |&(_, props)| props);
        let number_boundary = (previous & NUMERIC) != (current & NUMERIC);
        let case_boundary = current & UPPER != 0
            && (previous & LOWER != 0 || previous & UPPER != 0 && next & LOWER != 0);
        if number_boundary || case_boundary {
            words.push(Term::new(text, bytes.start + start..bytes.start + pos));
            start = pos;
        }
        previous = current;
    }
    words.push(Term::new(text, bytes.start + start..bytes.end));
}

fn symbols(text: &str, bytes: Range<usize>, visit: &mut impl FnMut(Atom)) {
    for found in SYMBOL.find_iter(&text[bytes.clone()]) {
        let start = bytes.start + found.start();
        let end = bytes.start + found.end();
        let mut words = Vec::new();
        let mut part = None;
        for (offset, c) in found.as_str().char_indices() {
            if flags(c) & ALNUM != 0 {
                part.get_or_insert(start + offset);
            } else if let Some(begin) = part.take() {
                component(text, begin..start + offset, &mut words);
            }
        }
        if let Some(begin) = part {
            component(text, begin..end, &mut words);
        }
        if !words.is_empty() {
            visit(Atom {
                words,
                original: Some(Term::new(text, start..end)),
                punctuated: found.as_str().chars().any(|c| flags(c) & ALNUM == 0),
            });
        }
    }
}

fn analyze(text: &str, mut visit: impl FnMut(Atom)) {
    let mut offset = 0;
    for han in HAN.find_iter(text) {
        symbols(text, offset..han.start(), &mut visit);
        let mut chars = han.as_str().char_indices().peekable();
        while let Some((start, _)) = chars.next() {
            let Some(&(second, c)) = chars.peek() else {
                break;
            };
            visit(Atom {
                words: vec![Term::new(
                    text,
                    han.start() + start..han.start() + second + c.len_utf8(),
                )],
                original: None,
                punctuated: false,
            });
        }
        offset = han.end();
    }
    symbols(text, offset..text.len(), &mut visit);
}

pub(super) fn index_text(summary: Option<&str>, content: &str) -> (String, String) {
    let mut exact = Vec::new();
    let mut words = Vec::new();
    for text in [summary.unwrap_or_default(), content] {
        analyze(text, |atom| {
            if atom.original.is_none() || atom.is_code() {
                words.extend(atom.words.into_iter().map(|term| term.value));
            }
            if let Some(original) = atom.original {
                exact.push(original.value);
            }
        });
    }
    (exact.join(" "), words.join(" "))
}

pub(super) struct Stage {
    pub expression: String,
    exact: BTreeSet<String>,
    words: BTreeSet<String>,
}

impl Stage {
    fn new(exact: BTreeSet<String>, words: BTreeSet<String>, operator: &str) -> Self {
        let clauses: Vec<_> = exact
            .iter()
            .map(|term| format!("exact:\"{term}\""))
            .chain(words.iter().map(|term| format!("\"{term}\"")))
            .collect();
        Self {
            expression: clauses.join(operator),
            exact,
            words,
        }
    }
}

pub(super) fn search_stages(text: &str) -> Option<Vec<Stage>> {
    let mut atoms = Vec::new();
    analyze(text, |atom| atoms.push(atom));
    let exact: BTreeSet<_> = atoms
        .iter()
        .filter(|atom| atom.is_code())
        .filter_map(|atom| atom.original.as_ref().map(|term| term.value.clone()))
        .collect();
    let words: BTreeSet<_> = atoms
        .iter()
        .flat_map(|atom| &atom.words)
        .map(|term| term.value.clone())
        .collect();
    if words.is_empty() || exact.len() + words.len() > TERM_LIMIT {
        return None;
    }
    let mut stages = Vec::new();
    if !exact.is_empty() {
        let ordinary_words = atoms
            .iter()
            .filter(|atom| !atom.is_code())
            .flat_map(|atom| &atom.words)
            .map(|term| term.value.clone())
            .collect();
        stages.push(Stage::new(exact, ordinary_words, " AND "));
        if let [atom] = atoms.as_slice()
            && atom.punctuated
            && let Some(term) = &atom.original
            && text.trim_matches(space) == &text[term.bytes.clone()]
        {
            return Some(stages);
        }
    }
    stages.push(Stage::new(BTreeSet::new(), words.clone(), " AND "));
    if words.len() > 1 {
        stages.push(Stage::new(BTreeSet::new(), words, " OR "));
    }
    Some(stages)
}

pub(super) fn trace_excerpt(content: &str, stage: &Stage) -> String {
    let (prefix, body) = match content.split_once('\n') {
        Some((heading, rest)) => {
            let heading = heading.trim_matches(space);
            if (1..=64).contains(&heading.chars().count()) && !rest.trim_matches(space).is_empty() {
                (format!("{heading} · "), rest)
            } else {
                (String::new(), content)
            }
        }
        None => (String::new(), content),
    };
    let budget = SUMMARY_LIMIT - prefix.chars().count();
    let positions: Vec<_> = body
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(body.len()))
        .collect();
    let count = positions.len() - 1;
    if count <= budget {
        return prefix + body.trim_matches(space);
    }
    let mut anchor = 0;
    let mut longest = 0;
    let mut matched_exact = false;
    analyze(body, |atom| {
        if matched_exact {
            return;
        }
        if let Some(term) = &atom.original
            && stage.exact.contains(&term.value)
        {
            anchor = positions.partition_point(|&pos| pos < term.bytes.start);
            matched_exact = true;
            return;
        }
        let original = if atom.is_code() {
            atom.original.as_ref()
        } else {
            None
        };
        for term in atom.words.iter().chain(original) {
            if stage.words.contains(&term.value) {
                let start = positions.partition_point(|&pos| pos < term.bytes.start);
                let end = positions.partition_point(|&pos| pos < term.bytes.end);
                if end - start > longest {
                    anchor = start;
                    longest = end - start;
                }
            }
        }
    });
    let start = anchor.saturating_sub(budget / 4).min(count - budget + 1);
    let end = start + budget - usize::from(start > 0);
    let begin_marker = if start > 0 { "…" } else { "" };
    let (end, end_marker) = if end < count {
        (end - 1, "…")
    } else {
        (end, "")
    };
    format!(
        "{prefix}{begin_marker}{}{end_marker}",
        body[positions[start]..positions[end]].trim_matches(space)
    )
}
