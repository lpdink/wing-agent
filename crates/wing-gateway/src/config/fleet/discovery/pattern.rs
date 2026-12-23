use std::{collections::HashSet, io};

use glob::Pattern;

use super::{Budget, limit};

pub(super) enum NamePattern {
    Literal(String),
    Glob(Vec<Piece>),
}

pub(super) struct Piece {
    pattern: Pattern,
    width: usize,
    cost: usize,
}

impl NamePattern {
    pub fn compile(value: &str, classes: bool, budget: &mut Budget<'_>) -> io::Result<Self> {
        budget.charge(1 + value.len())?;
        if !value.contains(['*', '?']) && !(classes && value.contains('[')) {
            return Ok(Self::Literal(value.into()));
        }
        if value.len() > 4096 {
            return Err(limit("Fleet SSH wildcard pattern exceeds the size limit"));
        }
        let chars = value.chars().collect::<Vec<_>>();
        let classes = classes && valid_classes(&chars);
        let mut segments = Vec::new();
        let mut source = String::new();
        let mut width = 0;
        let mut cursor = 0;
        while cursor < chars.len() {
            match chars[cursor] {
                '*' => {
                    segments.push(Piece::compile(&source, width));
                    source.clear();
                    width = 0;
                    while chars.get(cursor) == Some(&'*') {
                        cursor += 1;
                    }
                    continue;
                }
                '[' if classes => {
                    let end = class_end(&chars, cursor).expect("validated glob class");
                    source.extend(&chars[cursor..=end]);
                    cursor = end;
                }
                '[' => source.push_str("[[]"),
                c => source.push(c),
            }
            width += 1;
            cursor += 1;
        }
        segments.push(Piece::compile(&source, width));
        Ok(Self::Glob(segments))
    }

    pub fn matches(&self, value: &str, budget: &mut Budget<'_>) -> io::Result<bool> {
        budget.charge(value.len().max(1))?;
        let Self::Glob(parts) = self else {
            return Ok(matches!(self, Self::Literal(word) if word == value));
        };
        let Some((first, tail)) = parts.split_first() else {
            return Ok(false);
        };
        let Some((last, middle)) = tail.split_last() else {
            budget.charge(first.cost)?;
            return Ok(first.pattern.matches(value));
        };
        let Some((head, rest)) = first.split(value) else {
            return Ok(false);
        };
        let Some((mut remaining, end)) = last.split_back(rest) else {
            return Ok(false);
        };
        budget.charge(first.cost + last.cost)?;
        if !first.pattern.matches(head) || !last.pattern.matches(end) {
            return Ok(false);
        }
        // Each piece has fixed width. The earliest match leaves the most input for later pieces.
        for part in middle {
            loop {
                budget.charge(part.cost)?;
                let Some((prefix, rest)) = part.split(remaining) else {
                    return Ok(false);
                };
                if part.pattern.matches(prefix) {
                    remaining = rest;
                    break;
                }
                let Some(next) = remaining.chars().next() else {
                    return Ok(false);
                };
                remaining = &remaining[next.len_utf8()..];
            }
        }
        Ok(true)
    }
}

impl Piece {
    fn compile(source: &str, width: usize) -> Self {
        Self {
            pattern: Pattern::new(source).expect("validated glob piece contains no free stars"),
            width,
            cost: source.len().max(1),
        }
    }

    fn split<'a>(&self, value: &'a str) -> Option<(&'a str, &'a str)> {
        let pivot = boundary(value.char_indices(), self.width, value.len())?;
        Some(value.split_at(pivot))
    }

    fn split_back<'a>(&self, value: &'a str) -> Option<(&'a str, &'a str)> {
        let mut chars = value.char_indices().rev();
        let pivot = if self.width == 0 {
            value.len()
        } else {
            chars.nth(self.width - 1)?.0
        };
        Some(value.split_at(pivot))
    }
}

fn boundary(mut chars: std::str::CharIndices<'_>, width: usize, end: usize) -> Option<usize> {
    if width == 0 {
        return Some(0);
    }
    chars.nth(width - 1)?;
    Some(chars.next().map_or(end, |(index, _)| index))
}

fn class_end(chars: &[char], start: usize) -> Option<usize> {
    let first = start + 1 + usize::from(chars.get(start + 1) == Some(&'!'));
    chars
        .get(first + 1..)?
        .iter()
        .position(|&c| c == ']')
        .map(|index| first + 1 + index)
}

fn valid_classes(chars: &[char]) -> bool {
    let mut index = 0;
    while let Some(c) = chars.get(index) {
        if *c == '[' {
            let Some(end) = class_end(chars, index) else {
                return false;
            };
            index = end;
        }
        index += 1;
    }
    true
}

#[derive(Default)]
pub(super) struct Names {
    literal: HashSet<String>,
    wildcard: Vec<NamePattern>,
}

impl Names {
    pub fn insert(
        &mut self,
        pattern: &str,
        classes: bool,
        budget: &mut Budget<'_>,
    ) -> io::Result<()> {
        match NamePattern::compile(pattern, classes, budget)? {
            NamePattern::Literal(word) => {
                self.literal.insert(word);
            }
            compiled => self.wildcard.push(compiled),
        }
        Ok(())
    }

    pub fn contains_literal(&self, value: &str) -> bool {
        self.literal.contains(value)
    }

    pub fn matches(&self, value: &str, budget: &mut Budget<'_>) -> io::Result<bool> {
        budget.charge(value.len().max(1))?;
        if self.contains_literal(value) {
            return Ok(true);
        }
        for pattern in &self.wildcard {
            if pattern.matches(value, budget)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
pub(super) struct HostPatterns {
    positive: Names,
    negative: Names,
}

impl HostPatterns {
    pub fn compile<'a>(
        patterns: impl Iterator<Item = &'a str>,
        case_sensitive: bool,
        budget: &mut Budget<'_>,
    ) -> io::Result<Self> {
        let mut result = Self::default();
        for pattern in patterns {
            let (set, pattern) = match pattern.strip_prefix('!') {
                Some(pattern) => (&mut result.negative, pattern),
                None => (&mut result.positive, pattern),
            };
            if case_sensitive {
                set.insert(pattern, false, budget)?;
            } else {
                set.insert(&pattern.to_ascii_lowercase(), false, budget)?;
            }
        }
        Ok(result)
    }

    pub fn declared(&self, value: &str) -> bool {
        self.positive.contains_literal(value)
    }

    pub fn excluded(&self, value: &str, budget: &mut Budget<'_>) -> io::Result<bool> {
        self.negative.matches(value, budget)
    }

    pub fn matches(&self, value: &str, budget: &mut Budget<'_>) -> io::Result<bool> {
        Ok(self.positive.matches(value, budget)? && !self.excluded(value, budget)?)
    }
}
