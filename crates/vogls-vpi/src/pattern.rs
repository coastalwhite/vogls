//! Globs over hierarchical names, compiled for fast matching.

use std::ops::Range;

use vogls::frontend::ident_table::{IdentId, IdentTable};

/// A set of globs, which matches the paths that at least one of them matches. A path is the names
/// from the top-level module down to a node.
///
/// In a glob:
/// - `.` separates the segments, each of which matches one name of the path.
/// - `*` matches any sequence of characters in a name. At the start or the end of the glob, it also
///   matches any number of names before or after.
/// - `?` matches any one character of a name.
/// - `\` makes the character after it an ordinary one, e.g. `\.` for a `.` in an escaped identifier.
pub struct Pattern<'a> {
    /// The names of the paths, and the text in the nodes.
    idents: &'a IdentTable,
    /// The children of the [`PatternNode::Concat`]s, and then the segments of all globs in order.
    nodes: Vec<PatternNode>,
    globs: Box<[Segments]>,
}

/// The number of segments of a glob, each of which is a node that matches one name. The top two bits
/// are flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segments(u64);

impl Segments {
    /// The path can have more names before the segments.
    const START_GLOB: u64 = 1 << 63;
    /// The path can have more names after the segments.
    const END_GLOB: u64 = 1 << 62;

    fn new(len: usize, start_glob: bool, end_glob: bool) -> Self {
        let len = len as u64;
        debug_assert!(len < Self::END_GLOB);
        let start_glob = if start_glob { Self::START_GLOB } else { 0 };
        let end_glob = if end_glob { Self::END_GLOB } else { 0 };
        Self(len | start_glob | end_glob)
    }

    fn len(self) -> usize {
        (self.0 & !(Self::START_GLOB | Self::END_GLOB)) as usize
    }

    fn start_glob(self) -> bool {
        self.0 & Self::START_GLOB != 0
    }

    fn end_glob(self) -> bool {
        self.0 & Self::END_GLOB != 0
    }
}

/// Matches a name, or a part of one below a [`PatternNode::Concat`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PatternNode {
    Always,
    AnyChar,
    Exact(IdentId),
    StartsWith(IdentId),
    EndsWith(IdentId),
    /// The name consists of parts that the nodes match in order. The nodes are only `Always`,
    /// `AnyChar` and `Exact`.
    Concat(Range<usize>),
}

impl<'a> Pattern<'a> {
    /// Compiles `globs` to match paths with the names in `idents`. This adds the text of the globs to
    /// `idents`.
    pub fn compile(globs: &[impl AsRef<str>], idents: &'a mut IdentTable) -> Self {
        let mut nodes = Vec::new();
        let mut segments = Vec::new();
        let globs = globs
            .iter()
            .map(|glob| compile_glob(glob.as_ref(), idents, &mut nodes, &mut segments))
            .collect();
        nodes.extend(segments);
        Self {
            idents,
            nodes,
            globs,
        }
    }

    /// Whether a glob matches `path`, whose names are in the table that this was compiled with.
    pub fn matches(&self, path: &[IdentId]) -> bool {
        // The segments are at the end of the nodes, so this goes through the globs from the last one.
        let mut nodes = &self.nodes[..];
        self.globs.iter().rev().any(|&glob| {
            let (before, segments) = nodes.split_at(nodes.len() - glob.len());
            nodes = before;
            self.glob_matches(glob, segments, path)
        })
    }

    fn glob_matches(&self, glob: Segments, segments: &[PatternNode], path: &[IdentId]) -> bool {
        let Some(extra) = path.len().checked_sub(segments.len()) else {
            return false;
        };
        // The possible numbers of names before the segments.
        let mut starts = match (glob.start_glob(), glob.end_glob()) {
            (false, false) if extra > 0 => return false,
            (false, _) => 0..=0,
            (true, false) => extra..=extra,
            (true, true) => 0..=extra,
        };
        starts.any(|start| {
            let mut names = segments.iter().zip(&path[start..]);
            names.all(|(node, &name)| self.name_matches(node, name))
        })
    }

    fn name_matches(&self, node: &PatternNode, id: IdentId) -> bool {
        let name = &self.idents[id];
        match node {
            PatternNode::Always => true,
            PatternNode::AnyChar => name.len() == 1,
            PatternNode::Exact(text) => id == *text,
            PatternNode::StartsWith(prefix) => name.starts_with(&self.idents[*prefix]),
            PatternNode::EndsWith(suffix) => name.ends_with(&self.idents[*suffix]),
            PatternNode::Concat(parts) => {
                self.concat_matches(&self.nodes[parts.clone()], name.as_bytes())
            }
        }
    }

    fn concat_matches(&self, mut parts: &[PatternNode], mut name: &[u8]) -> bool {
        // The parts after the last `Always`, and the name after what it matched up to. It first
        // matches nothing, and then one more character each time that the parts after it fail.
        let mut retry = None;
        loop {
            let after = match parts.split_first() {
                None if name.is_empty() => return true,
                None => None,
                Some((part, rest)) => {
                    parts = rest;
                    match part {
                        PatternNode::Always => {
                            retry = Some((rest, name));
                            Some(name)
                        }
                        PatternNode::AnyChar => name.get(1..),
                        PatternNode::Exact(text) => {
                            name.strip_prefix(self.idents[*text].as_bytes())
                        }
                        _ => unreachable!("{part:?} in a `Concat`"),
                    }
                }
            };
            if let Some(after) = after {
                name = after;
                continue;
            }
            let Some((retry_parts, [_, retry_name @ ..])) = retry else {
                return false;
            };
            retry = Some((retry_parts, retry_name));
            (parts, name) = (retry_parts, retry_name);
        }
    }
}

/// Adds the segments of `glob` to `segments`, and their children to `nodes`.
fn compile_glob(
    glob: &str,
    idents: &mut IdentTable,
    nodes: &mut Vec<PatternNode>,
    segments: &mut Vec<PatternNode>,
) -> Segments {
    let start = segments.len();
    let mut end_glob = false;
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = glob.chars();
    loop {
        let c = chars.next();
        match c {
            Some('*' | '?' | '.') | None => {}
            Some('\\') => {
                text.push(chars.next().unwrap_or('\\'));
                continue;
            }
            Some(c) => {
                text.push(c);
                continue;
            }
        }
        if !text.is_empty() {
            parts.push(PatternNode::Exact(idents.get_or_insert(&text)));
            text.clear();
        }
        match c {
            Some('*') if parts.last() == Some(&PatternNode::Always) => {}
            Some('*') => parts.push(PatternNode::Always),
            Some('?') => parts.push(PatternNode::AnyChar),
            _ => {
                end_glob = parts.last() == Some(&PatternNode::Always);
                segments.push(compile_segment(std::mem::take(&mut parts), nodes));
            }
        }
        if c.is_none() {
            break;
        }
    }
    Segments::new(segments.len() - start, glob.starts_with('*'), end_glob)
}

/// The simplest node that matches what `parts` match in order.
fn compile_segment(parts: Vec<PatternNode>, nodes: &mut Vec<PatternNode>) -> PatternNode {
    match parts[..] {
        [PatternNode::Always] => PatternNode::Always,
        [PatternNode::Exact(name)] => PatternNode::Exact(name),
        [PatternNode::Exact(prefix), PatternNode::Always] => PatternNode::StartsWith(prefix),
        [PatternNode::Always, PatternNode::Exact(suffix)] => PatternNode::EndsWith(suffix),
        _ => {
            let start = nodes.len();
            nodes.extend(parts);
            PatternNode::Concat(start..nodes.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(glob: &str, path: &[&str]) -> bool {
        let mut idents = IdentTable::default();
        let path: Vec<_> = path.iter().map(|n| idents.get_or_insert(n)).collect();
        Pattern::compile(&[glob], &mut idents).matches(&path)
    }

    #[test]
    fn names() {
        assert!(matches("top.u.a", &["top", "u", "a"]));
        assert!(matches("top.r[1].c", &["top", "r[1]", "c"]));
        assert!(!matches("top", &["top", "a"]));
        assert!(!matches("topa", &["top", "a"]));
        assert!(!matches("", &["top"]));
        assert!(matches("top.u?.a", &["top", "u1", "a"]));
        assert!(!matches("top.u?.a", &["top", "u12", "a"]));
        assert!(!matches("top?a", &["top", "a"]));
    }

    #[test]
    fn globs() {
        // At the start and the end, also for more names.
        assert!(matches("*", &["top", "a"]));
        assert!(matches("top.*", &["top", "a"]));
        assert!(matches("top.*", &["top", "u", "a"]));
        assert!(!matches("top.*", &["top"]));
        assert!(matches("top.u*", &["top", "u1", "a"]));
        assert!(matches("*.count", &["top", "u", "count"]));
        assert!(!matches("*.count", &["count"]));
        assert!(matches("*_q", &["top", "u", "a_q"]));
        assert!(matches("*u.v*", &["top", "u", "v1", "a"]));
        assert!(!matches("*u.v*", &["top", "u", "w", "v1"]));
        // In the middle, only in one name.
        assert!(matches("top.*.a", &["top", "u", "a"]));
        assert!(!matches("top.*.a", &["top", "u", "v", "a"]));
        assert!(!matches("top.*.a", &["top", "a"]));
        assert!(matches("top.u*v.a", &["top", "u1v", "a"]));
        assert!(!matches("t*a", &["top", "a"]));
    }

    #[test]
    fn escapes() {
        assert!(!matches("top.e.x", &["top", "e.x"]));
        assert!(matches(r"top.e\.x", &["top", "e.x"]));
        assert!(!matches(r"top.e\.x", &["top", "e", "x"]));
        assert!(matches("top.e?x", &["top", "e.x"]));
        assert!(!matches("*.x", &["e.x"]));
        assert!(matches(r"\*\?\\", &[r"*?\"]));
        assert!(!matches(r"\*", &["a"]));
        assert!(!matches(r"a\*", &["a*", "b"]));
        assert!(matches("a\\", &["a\\"]));
    }

    #[test]
    fn sets() {
        let mut idents = IdentTable::default();
        let [top, a, b, c] = ["top", "a", "b", "c"].map(|name| idents.get_or_insert(name));
        let pattern = Pattern::compile(&["x", "t?p.a", "*.c"], &mut idents);
        assert!(pattern.matches(&[top, a]));
        assert!(pattern.matches(&[top, b, c]));
        assert!(!pattern.matches(&[top, b]));
        assert!(!pattern.matches(&[top, a, b]));
        // The children of all globs are before the segments.
        let pattern = Pattern::compile(&["t?p.a", "b?*.*", "a.?*?"], &mut idents);
        assert!(pattern.matches(&[top, a]));
        assert!(!pattern.matches(&[top, b]));
        assert!(!pattern.matches(&[a, top, b]));
        assert!(pattern.matches(&[a, top]));
        assert!(!Pattern::compile(&[""; 0], &mut idents).matches(&[top]));
    }

    #[test]
    fn segments() {
        for (start_glob, end_glob) in [(false, false), (false, true), (true, false), (true, true)] {
            let segments = Segments::new(3, start_glob, end_glob);
            assert_eq!(segments.len(), 3);
            assert_eq!(segments.start_glob(), start_glob);
            assert_eq!(segments.end_glob(), end_glob);
        }
    }

    #[test]
    fn compile() {
        use PatternNode as N;
        let check =
            |glob, segments, start_glob, end_glob, nodes: &dyn Fn(&IdentTable) -> Vec<N>| {
                let mut idents = IdentTable::default();
                let pattern = Pattern::compile(&[glob], &mut idents);
                let segments = Segments::new(segments, start_glob, end_glob);
                assert_eq!(*pattern.globs, [segments], "{glob}");
                assert_eq!(pattern.nodes, nodes(pattern.idents), "{glob}");
            };
        check("**", 1, true, true, &|_| vec![N::Always]);
        check(r"a.b\.c", 2, false, false, &|t| {
            vec![
                N::Exact(t.get("a").unwrap()),
                N::Exact(t.get("b.c").unwrap()),
            ]
        });
        check("*a.b*", 2, true, true, &|t| {
            vec![
                N::EndsWith(t.get("a").unwrap()),
                N::StartsWith(t.get("b").unwrap()),
            ]
        });
        check("a?.*.b", 3, false, false, &|t| {
            vec![
                N::Exact(t.get("a").unwrap()),
                N::AnyChar,
                N::Concat(0..2),
                N::Always,
                N::Exact(t.get("b").unwrap()),
            ]
        });
    }

    /// Whether `glob` matches the text of a path, by trying everything. `None` is a separator.
    fn reference(glob: &str, is_start: bool, path: &[Option<char>]) -> bool {
        let mut chars = glob.chars();
        let c = chars.next();
        let rest = chars.as_str();
        match (c, path) {
            (None, _) => path.is_empty(),
            (Some('*'), _) => (0..=path.len())
                .take_while(|&i| is_start || rest.is_empty() || !path[..i].contains(&None))
                .any(|i| reference(rest, false, &path[i..])),
            (Some(_), []) => false,
            (Some('?'), [first, path @ ..]) => first.is_some() && reference(rest, false, path),
            (Some('.'), [first, path @ ..]) => first.is_none() && reference(rest, false, path),
            (Some('\\'), [first, path @ ..]) => {
                *first == chars.next() && reference(chars.as_str(), false, path)
            }
            (Some(c), [first, path @ ..]) => *first == Some(c) && reference(rest, false, path),
        }
    }

    /// Compares all short globs to `reference`.
    #[test]
    fn compiled_as_reference() {
        let mut idents = IdentTable::default();
        let ids = ["a", "b", "ab", "ba", "a.b", "b."].map(|name| idents.get_or_insert(name));
        let mut paths = Vec::new();
        for a in ids {
            paths.push(vec![a]);
            for b in ids {
                paths.push(vec![a, b]);
                paths.extend(ids.map(|c| vec![a, b, c]));
            }
        }
        let text = |path: &Vec<IdentId>| {
            let names = path.iter().map(|&name| idents[name].chars().map(Some));
            let mut text = Vec::new();
            for name in names {
                if !text.is_empty() {
                    text.push(None);
                }
                text.extend(name);
            }
            text
        };
        let paths: Vec<_> = paths.iter().map(|path| (path, text(path))).collect();

        let mut globs = vec![String::new()];
        let mut start = 0;
        for _ in 0..5 {
            let end = globs.len();
            for i in start..end {
                for part in ["a", "b", ".", r"\.", "*", "?"] {
                    globs.push(format!("{}{part}", globs[i]));
                }
            }
            start = end;
        }

        for glob in globs {
            let pattern = Pattern::compile(&[&glob], &mut idents);
            for (path, text) in &paths {
                let expected = reference(&glob, true, text);
                assert_eq!(pattern.matches(path), expected, "{glob} on {text:?}");
            }
        }
    }
}
