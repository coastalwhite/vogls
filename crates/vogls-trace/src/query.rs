//! The query language used to select symbols.
//!
//! A query is a dotted path through the design hierarchy that starts at a top-level module.
//! Each component of the path is one of:
//! - `*`, which matches any symbol at this level,
//! - a name of ASCII letters, digits, `_` and `$`, which matches the symbol of that name,
//! - a quoted name, such as `"a.b"`, which matches the symbol of that name verbatim. Inside the
//!   quotes, `\"` stands for `"` and `\\` for `\`.
//!
//! A query selects the symbols its whole path matches. A query that matches nothing selects
//! nothing, which is not an error.
//!
//! # Examples
//!
//! ```text
//! # The instance `aes_m3` in the top-level module `tb`.
//! tb.aes_m3
//! # The symbol `state` in every instance directly below `tb`.
//! tb.*.state
//! ```

use std::ops::Range;

use vogls::VSymbolTable;
use vogls::frontend::ident_table::IdentTable;
use vogls::frontend::symbol_table::SymbolId;

#[derive(Clone)]
enum PathComponent {
    Segment(Range<usize>),
    Wildcard,
}

#[derive(Clone)]
pub struct Query {
    content: String,
    segments: Vec<PathComponent>,
}

impl Query {
    pub fn new(mut s: &str) -> Result<Self, ()> {
        let mut segments = Vec::new();
        let mut content = String::new();

        let segment;
        (s, segment) = take_path_component(s, &mut content)?;
        segments.push(segment);

        while !s.is_empty() {
            let segment;
            s = s.strip_prefix('.').ok_or(())?;
            (s, segment) = take_path_component(s, &mut content)?;
            segments.push(segment);
        }

        Ok(Self { content, segments })
    }

    pub fn foreach_symbol(
        &self,
        table: &VSymbolTable,
        ident_table: &IdentTable,
        mut f: impl FnMut(SymbolId),
    ) {
        const DEPTH_LIMIT: u32 = 1 << 16;

        struct StackItem<'a> {
            /// Current symbol in the symbol table. `None` is the root level.
            cur: Option<SymbolId>,

            /// Remaining query on the children of this item.
            rem_segments: &'a [PathComponent],

            depth: u32,
        }

        let mut stack: Vec<StackItem> = Vec::new();
        stack.push(StackItem {
            cur: None,
            rem_segments: &self.segments,
            depth: 0u32,
        });
        while let Some(item) = stack.pop() {
            let Some((segment, next_rem_segments)) = item.rem_segments.split_first() else {
                if let Some(cur) = item.cur {
                    f(cur);
                }
                continue;
            };

            let mut children = match item.cur {
                None => table.roots(),
                Some(cur) => table[cur].children(),
            };
            if let PathComponent::Segment(name) = segment {
                let Some(name) = ident_table.get(&self.content[name.clone()]) else {
                    continue;
                };
                let Some(sid) = children.iter().find(|&&sid| name == table[sid].name()) else {
                    continue;
                };
                children = std::slice::from_ref(sid);
            };

            if item.depth >= DEPTH_LIMIT {
                panic!("Reached depth limit in symbol query");
            }

            stack.extend(children.iter().map(|&sid| StackItem {
                cur: Some(sid),
                rem_segments: next_rem_segments,
                depth: item.depth + 1,
            }))
        }
    }
}

fn take_path_component<'a>(s: &'a str, data: &mut String) -> Result<(&'a str, PathComponent), ()> {
    let Some(&fst_byte) = s.as_bytes().first() else {
        return Err(());
    };

    if fst_byte == b'*' {
        return Ok((&s[1..], PathComponent::Wildcard));
    }

    let data_start = data.len();
    if fst_byte == b'"' {
        let mut escaped = false;
        let mut prev = 1;
        for (i, &b) in s[1..].as_bytes().iter().enumerate() {
            if !escaped && b == b'"' {
                let rem = &s[2 + i..];
                data.push_str(&s[prev..1 + i]);
                return Ok((rem, PathComponent::Segment(data_start..data.len())));
            }

            if escaped {
                data.push_str(&s[prev..i]);
                prev = 2 + i;
                match b {
                    b'"' => data.push('"'),
                    b'\\' => data.push('\\'),
                    _ => {
                        data.push('\\');
                        data.push(b.into())
                    }
                }
            }
            escaped = !escaped && b == b'\\';
        }

        return Err(());
    }

    let end = s
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$'))
        .unwrap_or(s.len());
    if end == 0 {
        return Err(());
    }
    let (seg, rem) = s.split_at(end);
    data.push_str(seg);
    Ok((rem, PathComponent::Segment(data_start..data.len())))
}
