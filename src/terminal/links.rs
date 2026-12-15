//! Links in terminal output: URLs, and paths to files that exist, with an
//! optional position (`path:line:col`, `path(line,col)`), as in den; and
//! the targets of the hyperlinks a program writes around its text (OSC 8).

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Url(String),
    File {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

/// Characters that end a token; parentheses stay, for `path(12,3)`.
fn is_break(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|')
}

const LEADING: &[char] = &['(', '[', '{', '"', '\''];
const TRAILING: &[char] = &['.', ',', ';', ':', ')', ']', '}', '"', '\'', '!', '?'];

static POSITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<path>.+?)(?::(?P<line>\d+)(?::(?P<col>\d+))?|\((?P<pline>\d+)(?:,\s*(?P<pcol>\d+))?\))?$").expect("valid regex")
});

/// The link in `line` (one character per cell) that covers column `col`,
/// with the columns it spans. Relative paths resolve against `cwd`; a path
/// counts only when `exists` says so.
pub fn find(
    line: &[char],
    col: usize,
    cwd: &Path,
    exists: impl Fn(&Path) -> bool,
) -> Option<(Range<usize>, Link)> {
    if col >= line.len() || is_break(line[col]) {
        return None;
    }
    let mut start = col;
    while start > 0 && !is_break(line[start - 1]) {
        start -= 1;
    }
    let mut end = col + 1;
    while end < line.len() && !is_break(line[end]) {
        end += 1;
    }
    while start < end && LEADING.contains(&line[start]) {
        start += 1;
    }
    if start >= end || col < start {
        return None;
    }

    let token: String = line[start..end].iter().collect();
    if token.starts_with("http://") || token.starts_with("https://") {
        let trimmed = token.trim_end_matches(TRAILING);
        let len = trimmed.chars().count();
        return (col < start + len).then(|| (start..start + len, Link::Url(trimmed.to_string())));
    }
    if token.starts_with("file://") {
        let trimmed = token.trim_end_matches(TRAILING);
        let len = trimmed.chars().count();
        return (col < start + len)
            .then(|| file_uri(trimmed, &exists))
            .flatten()
            .map(|link| (start..start + len, link));
    }

    // As written first, then without trailing punctuation.
    let mut candidate = token.as_str();
    loop {
        if let Some(link) = file_link(candidate, cwd, &exists) {
            let len = candidate.chars().count();
            return (col < start + len).then(|| (start..start + len, link));
        }
        let shorter = candidate.strip_suffix(TRAILING);
        match shorter {
            Some(shorter) if !shorter.is_empty() => candidate = shorter,
            _ => return None,
        }
    }
}

/// What a hyperlink's target opens: a web address as it is, and a file
/// (`file://` or a bare path, relative to `cwd`) in den when `exists` says
/// it is one.
pub fn from_uri(uri: &str, cwd: &Path, exists: impl Fn(&Path) -> bool) -> Option<Link> {
    let uri = uri.trim();
    if uri.is_empty() || uri.chars().any(char::is_control) {
        return None;
    }
    if uri.starts_with("file://") {
        return file_uri(uri, &exists);
    }
    let scheme = uri.split_once(':').is_some_and(|(scheme, _)| {
        // `C:\x` is a drive, not a scheme.
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    if scheme {
        return Some(Link::Url(uri.to_string()));
    }
    file_link(uri, cwd, &exists)
}

/// A `file://` URL to a file that `exists` knows: a page opens in the
/// browser, as the URL; another file in den, at the line of a `#L12` or
/// `:12` suffix.
fn file_uri(uri: &str, exists: &impl Fn(&Path) -> bool) -> Option<Link> {
    let (rest, fragment) = uri.split_once('#').unwrap_or((uri, ""));
    let rest = rest.split_once('?').map_or(rest, |(path, _)| path);
    let path = den_core::osc::parse_uri(rest)?;
    let page = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "html" | "htm" | "xhtml" | "svg"
        )
    });
    if page {
        return exists(&path).then(|| Link::Url(uri.to_string()));
    }
    if let Some(caps) = FRAGMENT.captures(fragment) {
        let number = |name: &str| caps.name(name).and_then(|m| m.as_str().parse::<u32>().ok());
        return exists(&path).then(|| Link::File {
            path,
            line: number("line"),
            column: number("col"),
        });
    }
    file_link(&path.to_string_lossy(), Path::new("/"), exists)
}

static FRAGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^L(?P<line>\d+)(?:C(?P<col>\d+))?").expect("valid regex"));

fn file_link(token: &str, cwd: &Path, exists: &impl Fn(&Path) -> bool) -> Option<Link> {
    let caps = POSITION.captures(token)?;
    let raw = caps.name("path")?.as_str();
    let number = |name: &str| caps.name(name).and_then(|m| m.as_str().parse::<u32>().ok());
    let line = number("line").or_else(|| number("pline"));
    let column = number("col").or_else(|| number("pcol"));
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    exists(&path).then_some(Link::File { path, line, column })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    fn at(text: &str, needle: &str) -> usize {
        text.find(needle).expect("needle in text")
    }

    fn cwd() -> PathBuf {
        PathBuf::from("C:/work")
    }

    fn exists(known: &'static [&'static str]) -> impl Fn(&Path) -> bool {
        move |path| known.iter().any(|k| path == Path::new(k))
    }

    #[test]
    fn urls_lose_trailing_punctuation() {
        let text = "see https://example.com/a?b=1, then";
        let (range, link) = find(&chars(text), at(text, "example"), &cwd(), |_| false).unwrap();
        assert_eq!(link, Link::Url("https://example.com/a?b=1".into()));
        assert_eq!(range, at(text, "https")..at(text, ","));
    }

    #[test]
    fn a_relative_path_with_a_position() {
        let text = "error at src/main.rs:12:5: oops";
        let (range, link) = find(
            &chars(text),
            at(text, "main"),
            &cwd(),
            exists(&["C:/work/src/main.rs"]),
        )
        .unwrap();
        assert_eq!(
            link,
            Link::File {
                path: "C:/work/src/main.rs".into(),
                line: Some(12),
                column: Some(5)
            }
        );
        assert_eq!(range, at(text, "src")..at(text, ": oops"));
    }

    #[test]
    fn the_parenthesised_position_form() {
        let text = "src/app.ts(3,14): error TS2304";
        let (_, link) = find(&chars(text), 2, &cwd(), exists(&["C:/work/src/app.ts"])).unwrap();
        assert_eq!(
            link,
            Link::File {
                path: "C:/work/src/app.ts".into(),
                line: Some(3),
                column: Some(14)
            }
        );
    }

    #[test]
    #[cfg(windows)]
    fn an_absolute_windows_path_keeps_its_drive() {
        let text = r"at C:\code\x.rs:7";
        let (_, link) = find(
            &chars(text),
            at(text, "code"),
            &cwd(),
            exists(&[r"C:\code\x.rs"]),
        )
        .unwrap();
        assert_eq!(
            link,
            Link::File {
                path: r"C:\code\x.rs".into(),
                line: Some(7),
                column: None
            }
        );
    }

    #[test]
    fn a_path_in_parentheses() {
        let text = "(see docs/guide.md)";
        let (_, link) = find(
            &chars(text),
            at(text, "guide"),
            &cwd(),
            exists(&["C:/work/docs/guide.md"]),
        )
        .unwrap();
        assert_eq!(
            link,
            Link::File {
                path: "C:/work/docs/guide.md".into(),
                line: None,
                column: None
            }
        );
    }

    #[test]
    fn a_file_url_in_the_text_loses_its_full_stop() {
        let text = "open file:///work/out/index.html.";
        let (range, link) = find(
            &chars(text),
            at(text, "index"),
            &cwd(),
            exists(&["/work/out/index.html"]),
        )
        .unwrap();
        assert_eq!(link, Link::Url("file:///work/out/index.html".into()));
        assert_eq!(range, at(text, "file")..text.len() - 1);
    }

    #[test]
    fn hyperlink_targets() {
        let known = exists(&["/work/a b.rs", "/work/page.html", "C:/work/src/x.rs"]);
        assert_eq!(
            from_uri("https://example.com/x", &cwd(), &known),
            Some(Link::Url("https://example.com/x".into()))
        );
        assert_eq!(
            from_uri("file:///work/a%20b.rs#L12C3", &cwd(), &known),
            Some(Link::File {
                path: "/work/a b.rs".into(),
                line: Some(12),
                column: Some(3)
            })
        );
        assert_eq!(
            from_uri("file://host/work/a%20b.rs:7", &cwd(), &known),
            Some(Link::File {
                path: "/work/a b.rs".into(),
                line: Some(7),
                column: None
            })
        );
        assert_eq!(
            from_uri("file:///work/page.html", &cwd(), &known),
            Some(Link::Url("file:///work/page.html".into()))
        );
        assert_eq!(
            from_uri("src/x.rs:4", &cwd(), &known),
            Some(Link::File {
                path: "C:/work/src/x.rs".into(),
                line: Some(4),
                column: None
            })
        );
        assert_eq!(from_uri("file:///work/gone.rs", &cwd(), &known), None);
        assert_eq!(from_uri("file:///work/gone.html", &cwd(), &known), None);
    }

    #[test]
    fn missing_files_are_not_links() {
        let text = "nothing/here.rs:3";
        assert!(find(&chars(text), 2, &cwd(), |_| false).is_none());
    }

    #[test]
    fn blank_cells_are_not_links() {
        let text = "a  b";
        assert!(find(&chars(text), 1, &cwd(), |_| true).is_none());
    }
}
