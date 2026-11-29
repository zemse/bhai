//! The regular expressions hook matchers are written in: the subset of JavaScript's that
//! names a tool, an agent or a source. Literals, `.`, classes, groups, `|`, anchors and
//! the counted and plain repeats. Matching backtracks under a step budget, so a pattern
//! that would take exponential time, or recurse deeper than the stack allows, fails to
//! match rather than hold up the call or overflow.

use anyhow::{Result, bail};
use std::cell::Cell;

/// Steps one match may take before it counts as no match.
const BUDGET: usize = 100_000;

/// Repeats one match may nest, each a few stack frames: `.*` on a name 2000 long
/// otherwise overflows a 2 MiB stack.
const DEPTH: usize = 512;

#[derive(Debug, Clone, PartialEq)]
pub struct Pattern(Vec<Vec<Piece>>);

#[derive(Debug, Clone, PartialEq)]
struct Piece {
    atom: Atom,
    min: usize,
    max: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
enum Atom {
    Char(char),
    Any,
    Class(bool, Vec<Item>),
    Group(Vec<Vec<Piece>>),
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq)]
enum Item {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

impl Item {
    fn has(&self, c: char) -> bool {
        match *self {
            Self::Range(low, high) => (low..=high).contains(&c),
            Self::Digit(not) => c.is_ascii_digit() != not,
            Self::Word(not) => (c.is_ascii_alphanumeric() || c == '_') != not,
            Self::Space(not) => c.is_whitespace() != not,
        }
    }
}

impl Pattern {
    pub fn parse(text: &str) -> Result<Self> {
        let chars: Vec<char> = text.chars().collect();
        let mut at = 0;
        let alternatives = alternatives(&chars, &mut at)?;
        if at < chars.len() {
            bail!("unmatched ) in hook matcher {text:?}");
        }
        Ok(Self(alternatives))
    }

    /// Whether the pattern matches anywhere in `text`, as JavaScript's `test` does.
    pub fn found(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let run = Run {
            text: &chars,
            steps: Cell::new(0),
            depth: Cell::new(0),
        };
        (0..=chars.len()).any(|start| run.alternatives(&self.0, start, &mut |_| true))
    }
}

fn alternatives(chars: &[char], at: &mut usize) -> Result<Vec<Vec<Piece>>> {
    let mut out = vec![Vec::new()];
    while let Some(&c) = chars.get(*at) {
        match c {
            ')' => break,
            '|' => {
                *at += 1;
                out.push(Vec::new());
            }
            _ => {
                let atom = atom(chars, at)?;
                let (min, max) = repeat(chars, at)?;
                if (min, max) != (1, Some(1)) && matches!(atom, Atom::Start | Atom::End) {
                    bail!("an anchor cannot repeat");
                }
                out.last_mut()
                    .expect("one alternative")
                    .push(Piece { atom, min, max });
            }
        }
    }
    Ok(out)
}

fn atom(chars: &[char], at: &mut usize) -> Result<Atom> {
    let c = chars[*at];
    *at += 1;
    Ok(match c {
        '.' => Atom::Any,
        '^' => Atom::Start,
        '$' => Atom::End,
        '(' => {
            if chars.get(*at) == Some(&'?') {
                if chars.get(*at + 1) != Some(&':') {
                    bail!("hook matchers take only (?: ) among the group flags");
                }
                *at += 2;
            }
            let inner = alternatives(chars, at)?;
            if chars.get(*at) != Some(&')') {
                bail!("unclosed ( in hook matcher");
            }
            *at += 1;
            Atom::Group(inner)
        }
        '[' => class(chars, at)?,
        '\\' => match escape(chars, at)? {
            Item::Range(c, _) => Atom::Char(c),
            item => Atom::Class(false, vec![item]),
        },
        '*' | '+' | '?' | '{' => bail!("nothing to repeat before {c}"),
        ']' | '}' => bail!("unmatched {c} in hook matcher"),
        c => Atom::Char(c),
    })
}

fn class(chars: &[char], at: &mut usize) -> Result<Atom> {
    let negated = chars.get(*at) == Some(&'^');
    if negated {
        *at += 1;
    }
    let mut items = Vec::new();
    loop {
        let Some(&c) = chars.get(*at) else {
            bail!("unclosed [ in hook matcher");
        };
        *at += 1;
        let low = match c {
            ']' if !items.is_empty() => return Ok(Atom::Class(negated, items)),
            '\\' => match escape(chars, at)? {
                Item::Range(c, _) => c,
                item => {
                    items.push(item);
                    continue;
                }
            },
            c => c,
        };
        let high = match (chars.get(*at), chars.get(*at + 1)) {
            (Some('-'), Some(&high)) if high != ']' => {
                *at += 2;
                if high == '\\' {
                    match escape(chars, at)? {
                        Item::Range(c, _) => c,
                        _ => bail!("a class range cannot end in a shorthand"),
                    }
                } else {
                    high
                }
            }
            _ => low,
        };
        if high < low {
            bail!("class range {low}-{high} is out of order");
        }
        items.push(Item::Range(low, high));
    }
}

/// What follows a `\`: a shorthand class, or the character itself as a range of one.
fn escape(chars: &[char], at: &mut usize) -> Result<Item> {
    let Some(&c) = chars.get(*at) else {
        bail!("a hook matcher cannot end in \\");
    };
    *at += 1;
    Ok(match c {
        'd' | 'D' => Item::Digit(c == 'D'),
        'w' | 'W' => Item::Word(c == 'W'),
        's' | 'S' => Item::Space(c == 'S'),
        't' => Item::Range('\t', '\t'),
        'n' => Item::Range('\n', '\n'),
        c if c.is_ascii_alphanumeric() => bail!("hook matchers do not take \\{c}"),
        c => Item::Range(c, c),
    })
}

fn repeat(chars: &[char], at: &mut usize) -> Result<(usize, Option<usize>)> {
    let bounds = match chars.get(*at) {
        Some('*') => (0, None),
        Some('+') => (1, None),
        Some('?') => (0, Some(1)),
        Some('{') => {
            let close = chars[*at..]
                .iter()
                .position(|&c| c == '}')
                .map(|end| *at + end);
            let Some(close) = close else {
                bail!("unclosed {{ in hook matcher");
            };
            let inside: String = chars[*at + 1..close].iter().collect();
            let number = |text: &str| text.trim().parse::<usize>().ok().filter(|n| *n <= 1000);
            let bounds = match inside.split_once(',') {
                None => number(&inside).map(|n| (n, Some(n))),
                Some((low, "")) => number(low).map(|n| (n, None)),
                Some((low, high)) => number(low).zip(number(high)).map(|(l, h)| (l, Some(h))),
            };
            let Some(bounds) = bounds.filter(|(l, h)| h.is_none_or(|h| *l <= h)) else {
                bail!("bad repeat {{{inside}}} in hook matcher");
            };
            *at = close;
            bounds
        }
        _ => return Ok((1, Some(1))),
    };
    *at += 1;
    // Lazy repeats find the same names as greedy ones; only where a match ends differs.
    if chars.get(*at) == Some(&'?') {
        *at += 1;
    }
    if matches!(chars.get(*at), Some('*' | '+' | '?' | '{')) {
        bail!("nothing to repeat in hook matcher");
    }
    Ok(bounds)
}

struct Run<'a> {
    text: &'a [char],
    steps: Cell<usize>,
    depth: Cell<usize>,
}

impl Run<'_> {
    fn spend(&self) -> bool {
        self.steps.set(self.steps.get() + 1);
        self.steps.get() <= BUDGET
    }

    fn alternatives(
        &self,
        alternatives: &[Vec<Piece>],
        at: usize,
        then: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        for pieces in alternatives {
            if self.sequence(pieces, at, then) {
                return true;
            }
        }
        false
    }

    fn sequence(&self, pieces: &[Piece], at: usize, then: &mut dyn FnMut(usize) -> bool) -> bool {
        match pieces.split_first() {
            None => then(at),
            Some((first, rest)) => {
                self.piece(first, 0, at, &mut |next| self.sequence(rest, next, then))
            }
        }
    }

    /// Greedy: one more of `piece` first, then what follows. A repeat that matched
    /// nothing is not taken again once its minimum is met, so `(a*)*` ends.
    fn piece(
        &self,
        piece: &Piece,
        count: usize,
        at: usize,
        then: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        if !self.spend() || self.depth.get() >= DEPTH {
            return false;
        }
        self.depth.set(self.depth.get() + 1);
        let found = self.repeat(piece, count, at, then);
        self.depth.set(self.depth.get() - 1);
        found
    }

    fn repeat(
        &self,
        piece: &Piece,
        count: usize,
        at: usize,
        then: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        if piece.max.is_none_or(|max| count < max)
            && self.atom(&piece.atom, at, &mut |next| {
                (next != at || count < piece.min) && self.piece(piece, count + 1, next, then)
            })
        {
            return true;
        }
        count >= piece.min && then(at)
    }

    fn atom(&self, atom: &Atom, at: usize, then: &mut dyn FnMut(usize) -> bool) -> bool {
        let one = |test: &dyn Fn(char) -> bool| self.text.get(at).is_some_and(|&c| test(c));
        match atom {
            Atom::Char(want) => one(&|c| c == *want) && then(at + 1),
            Atom::Any => one(&|c| c != '\n') && then(at + 1),
            Atom::Class(negated, items) => {
                one(&|c| items.iter().any(|item| item.has(c)) != *negated) && then(at + 1)
            }
            Atom::Group(inner) => self.alternatives(inner, at, then),
            Atom::Start => at == 0 && then(at),
            Atom::End => at == self.text.len() && then(at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(pattern: &str, text: &str) -> bool {
        Pattern::parse(pattern).unwrap().found(text)
    }

    #[test]
    fn finds_as_javascript_test_does() {
        assert!(found("mcp__memory__.*", "mcp__memory__create"));
        assert!(found("Notebook.*", "NotebookEdit"));
        assert!(found("^(edit|write)$", "write"));
        assert!(!found("^(edit|write)$", "rewrite"));
        assert!(found("edit", "multi_edit"));
        assert!(found("^mcp__[a-z-]+__read\\w*$", "mcp__git-hub__read_file"));
        assert!(!found("^mcp__[^_]+__x$", "mcp__a_b__x"));
        assert!(found("^a{2,3}$", "aaa") && !found("^a{2,3}$", "aaaa"));
        assert!(found("^x\\.y?$", "x.") && !found("^x\\.y?$", "xzy"));
        assert!(found("^(?:a|b)+c$", "abbac"));
        assert!(found("^[\\d_]+$", "1_2") && !found("^\\D$", "4"));
        assert!(found("", "anything"));
    }

    #[test]
    fn bad_patterns_are_errors() {
        for bad in [
            "(a", "a)", "[a", "*a", "a**", "a{3,1}", "(?i)a", "\\p", "^*", "[z-a]",
        ] {
            assert!(Pattern::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_runaway_pattern_stops_at_the_budget() {
        let pattern = Pattern::parse("^(a|a)*(a|a)*(a|a)*b$").unwrap();
        assert!(!pattern.found(&"a".repeat(1200)));
        assert!(found("^(a*)*$", "aaaa"));
        assert!(!found("^.*b$", &"a".repeat(200_000)));
        assert!(!found("^(?:(?:(?:.)))*b$", &"a".repeat(200_000)));
        assert!(found("^mcp__.*$", &format!("mcp__{}", "a".repeat(200))));
    }
}
