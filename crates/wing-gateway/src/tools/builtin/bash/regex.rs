use regex_automata::meta::Regex;
use regex_syntax::{
    ParserBuilder,
    hir::{Hir, HirKind, Repetition},
};

pub(super) fn compile(
    body: &str,
    flags: &str,
    depth: usize,
    input_len: usize,
) -> Result<Regex, String> {
    let mut parser = ParserBuilder::new();
    parser
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        // The pattern length bounds AST depth, so only the parser's representation can overflow.
        .nest_limit(u32::try_from(body.len()).unwrap_or(u32::MAX));
    // Thompson compilation recurses through groups, repetitions, concatenations and alternatives.
    let stack_bytes = (depth + 1) * 16 * 1024 + 64 * 1024;
    stacker::maybe_grow(stack_bytes, stack_bytes, || {
        let hir = parser.build().parse(body).map_err(|error| match error {
            regex_syntax::Error::Parse(error) => error.kind().to_string(),
            regex_syntax::Error::Translate(error) => error.kind().to_string(),
            error => error.to_string(),
        })?;
        let hir = fit_input(hir, input_len);
        Regex::builder()
            .configure(Regex::config().nfa_size_limit(None))
            .build_from_hir(&hir)
            .map_err(|error| error.to_string())
    })
}

fn fit_input(hir: Hir, input_len: usize) -> Hir {
    if hir
        .properties()
        .minimum_len()
        .is_some_and(|width| width > input_len)
    {
        return Hir::fail();
    }
    match hir.into_kind() {
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(literal) => Hir::literal(literal.0),
        HirKind::Class(class) => Hir::class(class),
        HirKind::Look(look) => Hir::look(look),
        HirKind::Repetition(rep) => fit_repetition(rep, input_len),
        HirKind::Capture(group) => fit_input(*group.sub, input_len),
        HirKind::Concat(parts) => Hir::concat(
            parts
                .into_iter()
                .map(|part| fit_input(part, input_len))
                .collect(),
        ),
        HirKind::Alternation(parts) => {
            alternatives(parts.into_iter().map(|part| fit_input(part, input_len)))
        }
    }
}

fn fit_repetition(mut rep: Repetition, input_len: usize) -> Hir {
    rep.sub = Box::new(fit_input(*rep.sub, input_len));
    let Some(width) = rep.sub.properties().minimum_len() else {
        return if rep.min == 0 {
            Hir::empty()
        } else {
            Hir::fail()
        };
    };
    let possible = u32::try_from(input_len / width.max(1)).unwrap_or(u32::MAX);
    if width == 0 && rep.min != 0 {
        let empty = empty_match(&rep.sub);
        if matches!(empty.kind(), HirKind::Empty) {
            // Any match with too few iterations can be padded anywhere with empty iterations.
            rep.min = 0;
        } else if rep.min > possible {
            // More iterations than input bytes require an empty match at a position visited by
            // the repetition. Once one exists there, it can be repeated to meet any minimum.
            let any = Hir::repetition(Repetition {
                min: 0,
                max: None,
                ..rep
            });
            return Hir::concat(vec![any.clone(), empty, any]);
        }
    } else if rep.min > possible {
        return Hir::fail();
    }
    if rep.max.is_some_and(|max| max >= possible) {
        // Every match uses at most `possible` nonempty iterations. Drop surplus empty ones.
        rep.max = None;
    }
    Hir::repetition(rep)
}

fn empty_match(hir: &Hir) -> Hir {
    match hir.kind() {
        HirKind::Empty => Hir::empty(),
        HirKind::Look(look) => Hir::look(*look),
        HirKind::Literal(_) | HirKind::Class(_) => Hir::fail(),
        HirKind::Repetition(rep) if rep.min == 0 => Hir::empty(),
        HirKind::Repetition(rep) => empty_match(&rep.sub),
        HirKind::Capture(group) => empty_match(&group.sub),
        HirKind::Concat(parts) => Hir::concat(parts.iter().map(empty_match).collect()),
        HirKind::Alternation(parts) => {
            let branches: Vec<_> = parts.iter().map(empty_match).collect();
            if branches
                .iter()
                .any(|part| matches!(part.kind(), HirKind::Empty))
            {
                Hir::empty()
            } else {
                alternatives(branches.into_iter())
            }
        }
    }
}

fn alternatives(parts: impl Iterator<Item = Hir>) -> Hir {
    // An impossible branch must not erase the remaining branches' minimum lengths.
    Hir::alternation(
        parts
            .filter(|part| part.properties().minimum_len().is_some())
            .collect(),
    )
}
