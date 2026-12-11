//! Sections and outlines of a concept body, by the chunker's rules for what
//! a heading is ([`super::chunk`]): where each section starts, how far it
//! runs, and how much it holds. Nothing is stored; an outline is parsed from
//! the document on request.
//!
//! A *section* is a heading and everything up to the next heading of any
//! level. The sections of a body tile it: joined in order, their texts are
//! the body exactly, line endings as written.

use super::chunk::{heading, is_fence};

/// One section of a concept body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The heading's breadcrumb, `"Setup › Database"`; empty for the prose
    /// before the first heading.
    pub heading_path: String,
    /// The heading's ATX level, 1–6; `0` for the prose before the first
    /// heading.
    pub level: u8,
    /// 1-based first body line (frontmatter excluded).
    pub start_line: u32,
    /// 1-based last body line, inclusive: the line before the next heading,
    /// or the body's last.
    pub end_line: u32,
    /// The section's size in bytes as written, line terminators included.
    pub bytes: usize,
}

/// Every section of `body`, in order: one per heading, plus the prose before
/// the first heading when there is any. A `#` inside a fenced code block is
/// code, not a heading.
pub fn sections(body: &str) -> Vec<Section> {
    let lengths = line_lengths(body);
    let total = lengths.len() as u32;
    let byte_at = |line: u32| lengths[..line as usize].iter().sum::<usize>();

    let mut out = Vec::new();
    // Closes the section that runs from `current` to the line before `end`.
    let close = |current: (String, u8, u32), end: u32| Section {
        heading_path: current.0,
        level: current.1,
        start_line: current.2 + 1,
        end_line: end,
        bytes: byte_at(end) - byte_at(current.2),
    };
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut in_code = false;
    // The section being collected: breadcrumb, level and first line (0-based).
    let mut current: (String, u8, u32) = (String::new(), 0, 0);
    for (index, line) in body.lines().enumerate() {
        if is_fence(line) {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        let Some((level, text)) = heading(line) else {
            continue;
        };
        let index = index as u32;
        if index > current.2 {
            out.push(close(current, index));
        }
        while stack.last().is_some_and(|(l, _)| *l >= level) {
            stack.pop();
        }
        stack.push((level, text.to_string()));
        current = (
            stack
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join(" › "),
            level,
            index,
        );
    }
    if total > current.2 {
        out.push(close(current, total));
    }
    out
}

/// The text of `section` in `body`, as written: its line range, line
/// endings included.
///
/// # Panics
///
/// If `section` is not from [`sections`]`(`body`)`.
pub fn text<'a>(body: &'a str, section: &Section) -> &'a str {
    let lengths = line_lengths(body);
    let start: usize = lengths[..section.start_line as usize - 1].iter().sum();
    let end: usize = lengths[..section.end_line as usize].iter().sum();
    &body[start..end]
}

/// The prose under `section` and under every section nested beneath it: a
/// line range from its heading to the line before the next heading of its
/// own level or higher. The prose before the first heading is its own
/// subtree.
pub fn subtree(sections: &[Section], section: &Section) -> (u32, u32) {
    let Some(index) = sections
        .iter()
        .position(|s| s.start_line == section.start_line)
    else {
        return (section.start_line, section.end_line);
    };
    let mut end = section.end_line;
    if section.level > 0 {
        for nested in &sections[index + 1..] {
            if nested.level <= section.level {
                break;
            }
            end = nested.end_line;
        }
    }
    (section.start_line, end)
}

/// Why [`find`] could not name one section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// No section has that heading path, nor that heading text.
    NotFound,
    /// That heading text belongs to `n` sections: a full heading path is
    /// needed.
    Ambiguous(usize),
}

impl Section {
    /// The section's own heading text: the last link of its breadcrumb.
    pub fn heading_text(&self) -> &str {
        self.heading_path.rsplit(" › ").next().unwrap_or_default()
    }
}

/// The section `wanted` names: the one whose heading path is exactly
/// `wanted`, else the only one whose heading text alone is `wanted`. An
/// empty `wanted` is the prose before the first heading.
pub fn find<'a>(sections: &'a [Section], wanted: &str) -> std::result::Result<&'a Section, Miss> {
    if let Some(exact) = sections.iter().find(|s| s.heading_path == wanted) {
        return Ok(exact);
    }
    let mut matches = sections
        .iter()
        .filter(|s| s.level > 0 && s.heading_text() == wanted);
    let Some(first) = matches.next() else {
        return Err(Miss::NotFound);
    };
    match matches.count() {
        0 => Ok(first),
        more => Err(Miss::Ambiguous(more + 1)),
    }
}

/// The byte length of each line of `body`, its terminator included: one
/// entry per `body.lines()` item, in the same order, so line numbers agree
/// with the chunker's.
fn line_lengths(body: &str) -> Vec<usize> {
    let mut lengths = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let line = rest.lines().next().unwrap_or_default();
        let mut len = line.len();
        let after = &rest[len..];
        if after.starts_with("\r\n") {
            len += 2;
        } else if after.starts_with(['\n', '\r']) {
            len += 1;
        }
        lengths.push(len);
        rest = &rest[len..];
    }
    lengths
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "Intro prose.\n\n## Setup\n\nRun the installer.\n\n### Database\n\
                       Migrate first.\n\n## Deploy\n\n```md\n# Not a heading\n```\nPush.\n";

    #[test]
    fn sections_tile_the_body_exactly() {
        let found = sections(BODY);
        let joined: String = found.iter().map(|s| text(BODY, s)).collect();
        assert_eq!(
            joined, BODY,
            "line endings as written, nothing lost or doubled"
        );
        for pair in found.windows(2) {
            assert_eq!(pair[0].end_line + 1, pair[1].start_line, "gapless");
        }
        assert_eq!(found[0].start_line, 1);
        assert_eq!(found.last().unwrap().end_line, BODY.lines().count() as u32);
        for section in &found {
            assert_eq!(section.bytes, text(BODY, section).len());
        }
    }

    #[test]
    fn headings_carry_their_level_and_breadcrumb() {
        let found = sections(BODY);
        let paths: Vec<(&str, u8, u32, u32)> = found
            .iter()
            .map(|s| (s.heading_path.as_str(), s.level, s.start_line, s.end_line))
            .collect();
        assert_eq!(
            paths,
            [
                ("", 0, 1, 2),
                ("Setup", 2, 3, 6),
                ("Setup › Database", 3, 7, 9),
                ("Deploy", 2, 10, 15),
            ],
            "a fenced `#` is code; a heading ends the section before it"
        );
    }

    #[test]
    fn a_heading_with_nothing_beneath_it_is_still_a_section() {
        let found = sections("# Title\n\n## One\n## Two\n\nText.\n");
        let paths: Vec<&str> = found.iter().map(|s| s.heading_path.as_str()).collect();
        assert_eq!(paths, ["Title", "Title › One", "Title › Two"]);
        assert_eq!((found[1].start_line, found[1].end_line), (3, 3));
    }

    #[test]
    fn edge_bodies_tile_and_report_their_lines() {
        // Empty: no lines, no sections.
        assert!(sections("").is_empty());
        // Blank-only lines are the preamble.
        let found = sections("\n\n");
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].start_line, found[0].end_line), (1, 2));
        // No trailing newline.
        let body = "# A\nx";
        let found = sections(body);
        assert_eq!(found.len(), 1);
        assert_eq!(text(body, &found[0]), body);
        // CRLF, and non-ASCII text: sizes are bytes.
        let body = "# Übersicht\r\n\r\n## Datenbank\r\nSehr gut.\r\n";
        let found = sections(body);
        let joined: String = found.iter().map(|s| text(body, s)).collect();
        assert_eq!(joined, body);
        assert_eq!(found[1].heading_path, "Übersicht › Datenbank");
        assert_eq!(found[1].bytes, "## Datenbank\r\nSehr gut.\r\n".len());
    }

    #[test]
    fn find_takes_the_exact_path_then_a_unique_heading_text() {
        let found = sections(BODY);
        assert_eq!(find(&found, "Setup › Database").unwrap().level, 3);
        assert_eq!(
            find(&found, "Database").unwrap().heading_path,
            "Setup › Database"
        );
        assert_eq!(
            find(&found, "").unwrap().level,
            0,
            "the preamble by its empty path"
        );
        assert_eq!(find(&found, "Nope"), Err(Miss::NotFound));

        let found = sections("# A\n## B\n# C\n## B\n");
        assert_eq!(find(&found, "B"), Err(Miss::Ambiguous(2)));
        assert_eq!(find(&found, "C › B").unwrap().start_line, 4);
    }

    #[test]
    fn a_subtree_holds_the_nested_sections_and_no_more() {
        let found = sections(BODY);
        assert_eq!(subtree(&found, find(&found, "Setup").unwrap()), (3, 9));
        assert_eq!(subtree(&found, find(&found, "Database").unwrap()), (7, 9));
        assert_eq!(subtree(&found, find(&found, "Deploy").unwrap()), (10, 15));
        assert_eq!(
            subtree(&found, &found[0]),
            (1, 2),
            "the preamble is its own subtree"
        );
    }
}
