//! File layout templates such as `{year}/[{date}] [{time}] [{seq}] {filename}`.
//!
//! A layout is rendered to store an attachment and matched against existing
//! file names to find out which mails a directory already holds.

use std::path::PathBuf;

use crate::mail::MailId;

/// The default layout for directory targets. It is also the naming scheme of
/// older mail2files versions, so their files are recognised.
pub const DEFAULT_LAYOUT: &str = "{year}/[{date}] [{time}] [{seq}] {filename}";

/// Stands for one digit of the sequence number in a pattern.
const SEQ_WILDCARD: char = '\u{1}';

/// Last component of the legacy naming scheme.
pub const LEGACY_FILE_PATTERN: &str = "[{date}] [{time}] [{seq}] {filename}";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Lit(String),
    Year,
    Month,
    Day,
    Date,
    Time,
    Seq,
    Id,
    Filename,
    Stem,
    Ext,
}

/// A parsed layout template.
///
/// Placeholders: `{year}`, `{month}`, `{day}`, `{date}` (`YYYY-MM-DD`),
/// `{time}` (`HH-MM-SS`), `{seq}` (`NNNN`), `{id}`, `{filename}`, `{stem}`
/// and `{ext}`. Path components are separated by `/`. The last component
/// must contain the file name. The whole relative path must contain enough
/// of the id to identify the mail: `{id}`, or the date (`{date}` or
/// `{year}`, `{month}` and `{day}`), `{time}` and `{seq}`, in any
/// component. Such a layout produces unique names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    source: String,
    components: Vec<Vec<Token>>,
    unique: bool,
}

impl Layout {
    /// Parses and validates a template; rejects templates that do not
    /// produce unique names.
    pub fn parse(source: &str) -> Result<Self, String> {
        let layout = Self::parse_allow_ambiguous(source)?;
        if !layout.unique {
            return Err(format!(
                "layout {source:?} does not produce unique names: the path must contain {{id}}, \
                 or the date ({{date}} or {{year}}, {{month}} and {{day}}), {{time}} and {{seq}}"
            ));
        }
        Ok(layout)
    }

    /// Parses a template that may produce the same name for different
    /// mails. Check [`Layout::is_unique`]; such a layout cannot map files
    /// back to their mails.
    pub fn parse_allow_ambiguous(source: &str) -> Result<Self, String> {
        let mut components = Vec::new();
        for part in source.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(format!(
                    "layout {source:?}: empty, '.' or '..' path components are not allowed"
                ));
            }
            components.push(parse_component(part).map_err(|e| format!("layout {source:?}: {e}"))?);
        }
        let mut layout = Layout {
            source: source.to_string(),
            components,
            unique: false,
        };
        layout.validate()?;
        layout.unique = layout.identifies();
        Ok(layout)
    }

    /// Whether every mail gets its own names, so files can be mapped back
    /// to their mails.
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    /// The template text.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Number of path components (directories plus file name).
    pub fn depth(&self) -> usize {
        self.components.len()
    }

    fn validate(&self) -> Result<(), String> {
        let (last, dirs) = self
            .components
            .split_last()
            .expect("at least one component");
        for comp in dirs {
            if comp
                .iter()
                .any(|t| matches!(t, Token::Filename | Token::Stem | Token::Ext))
            {
                return Err(format!(
                    "layout {:?}: {{filename}}, {{stem}} and {{ext}} are only allowed in the file name",
                    self.source
                ));
            }
        }
        let names = last
            .iter()
            .filter(|t| matches!(t, Token::Filename | Token::Stem))
            .count();
        if names != 1 {
            return Err(format!(
                "layout {:?}: the file name must contain exactly one of {{filename}} or {{stem}}",
                self.source
            ));
        }
        Ok(())
    }

    fn identifies(&self) -> bool {
        let has = |t: &Token| self.components.iter().any(|c| c.contains(t));
        let has_date =
            has(&Token::Date) || (has(&Token::Year) && has(&Token::Month) && has(&Token::Day));
        has(&Token::Id) || (has_date && has(&Token::Time) && has(&Token::Seq))
    }

    /// Renders the relative path for an attachment of mail `id`. A legacy
    /// id without sequence number renders `{seq}` as `0000`.
    pub fn render(&self, id: &MailId, filename: &str) -> PathBuf {
        self.render_with(id, filename, &id.seq_text())
    }

    /// Like [`Layout::render`], but the four digits of the sequence number
    /// are wildcards. Match the result with [`Layout::matches`]: it finds
    /// the files of this attachment whatever sequence number they carry
    /// (older versions numbered attachments differently).
    pub fn render_any_seq(&self, id: &MailId, filename: &str) -> PathBuf {
        let wildcard: String = std::iter::repeat_n(SEQ_WILDCARD, 4).collect();
        self.render_with(id, filename, &wildcard)
    }

    /// Whether a path component rendered by [`Layout::render_any_seq`]
    /// matches an actual name.
    pub fn matches(pattern: &str, name: &str) -> bool {
        pattern.len() == name.len()
            && pattern
                .bytes()
                .zip(name.bytes())
                .all(|(p, n)| p == n || (p == SEQ_WILDCARD as u8 && n.is_ascii_digit()))
    }

    /// Whether a rendered component contains sequence wildcards.
    pub fn has_wildcard(component: &str) -> bool {
        component.contains(SEQ_WILDCARD)
    }

    fn render_with(&self, id: &MailId, filename: &str, seq: &str) -> PathBuf {
        let (stem, ext) = split_ext(filename);
        let mut path = PathBuf::new();
        for comp in &self.components {
            let mut text = String::new();
            for token in comp {
                match token {
                    Token::Lit(s) => text.push_str(s),
                    Token::Year => text.push_str(&id.year()),
                    Token::Month => text.push_str(&id.month()),
                    Token::Day => text.push_str(&id.day()),
                    Token::Date => text.push_str(&id.date()),
                    Token::Time => text.push_str(&id.clock()),
                    Token::Seq => text.push_str(seq),
                    Token::Id => text.push_str(&format!("{}_{}_{seq}", id.date(), id.clock())),
                    Token::Filename => text.push_str(filename),
                    Token::Stem => text.push_str(stem),
                    Token::Ext => text.push_str(ext),
                }
            }
            path.push(text);
        }
        path
    }

    /// Recovers the mail id from a file name, for layouts with a single
    /// path component.
    pub fn match_file_name(&self, name: &str) -> Option<MailId> {
        self.match_components(&[name])
    }

    /// Recovers the mail id from a path relative to the target root. The
    /// path must have as many components as the layout.
    pub fn match_path(&self, relative: &std::path::Path) -> Option<MailId> {
        let parts: Option<Vec<&str>> = relative
            .components()
            .map(|c| match c {
                std::path::Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        self.match_components(&parts?)
    }

    fn match_components(&self, parts: &[&str]) -> Option<MailId> {
        if !self.unique || parts.len() != self.components.len() {
            return None;
        }
        let mut caps = Captures::default();
        for (tokens, part) in self.components.iter().zip(parts) {
            if !match_tokens(tokens, part, &mut caps) {
                return None;
            }
        }
        caps.into_id()
    }
}

fn parse_component(text: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut lit = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        lit.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after
            .find('}')
            .ok_or_else(|| format!("unclosed placeholder in {text:?}"))?;
        let name = &after[..close];
        let token = match name {
            "year" => Token::Year,
            "month" => Token::Month,
            "day" => Token::Day,
            "date" => Token::Date,
            "time" => Token::Time,
            "seq" => Token::Seq,
            "id" => Token::Id,
            "filename" => Token::Filename,
            "stem" => Token::Stem,
            "ext" => Token::Ext,
            other => return Err(format!("unknown placeholder {{{other}}}")),
        };
        if !lit.is_empty() {
            tokens.push(Token::Lit(std::mem::take(&mut lit)));
        }
        tokens.push(token);
        rest = &after[close + 1..];
    }
    if rest.contains('}') {
        return Err(format!("stray '}}' in {text:?}"));
    }
    lit.push_str(rest);
    if !lit.is_empty() {
        tokens.push(Token::Lit(lit));
    }
    Ok(tokens)
}

fn split_ext(filename: &str) -> (&str, &str) {
    match filename.rfind('.') {
        Some(pos) if pos > 0 && pos + 1 < filename.len() => {
            (&filename[..pos], &filename[pos + 1..])
        }
        _ => (filename, ""),
    }
}

#[derive(Default, Clone)]
struct Captures {
    year: Option<String>,
    month: Option<String>,
    day: Option<String>,
    date: Option<String>,
    time: Option<String>,
    seq: Option<String>,
    id: Option<String>,
}

impl Captures {
    fn into_id(self) -> Option<MailId> {
        if let Some(id) = self.id {
            return id.parse().ok();
        }
        let date = match self.date {
            Some(d) => d,
            None => format!("{}-{}-{}", self.year?, self.month?, self.day?),
        };
        MailId::from_parts(&date, &self.time?, &self.seq?)
    }
}

fn fixed_width(token: &Token) -> Option<(usize, &'static str)> {
    // pattern: 'd' = digit, '-' / '_' = literal separators
    match token {
        Token::Year => Some((4, "dddd")),
        Token::Month | Token::Day => Some((2, "dd")),
        Token::Date => Some((10, "dddd-dd-dd")),
        Token::Time => Some((8, "dd-dd-dd")),
        Token::Seq => Some((4, "dddd")),
        Token::Id => Some((24, "dddd-dd-dd_dd-dd-dd_dddd")),
        _ => None,
    }
}

fn shape_matches(text: &str, shape: &str) -> bool {
    text.len() == shape.len()
        && text.bytes().zip(shape.bytes()).all(|(c, s)| match s {
            b'd' => c.is_ascii_digit(),
            other => c == other,
        })
}

fn match_tokens(tokens: &[Token], text: &str, caps: &mut Captures) -> bool {
    let Some((first, rest)) = tokens.split_first() else {
        return text.is_empty();
    };
    match first {
        Token::Lit(lit) => text
            .strip_prefix(lit.as_str())
            .is_some_and(|tail| match_tokens(rest, tail, caps)),
        Token::Filename | Token::Stem | Token::Ext => {
            // Variable width: try the longest candidate first.
            let mut ends: Vec<usize> = text.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
            ends.reverse();
            for end in ends {
                let candidate = &text[..end];
                if matches!(first, Token::Ext) && candidate.contains('.') {
                    continue;
                }
                let mut trial = caps.clone();
                if match_tokens(rest, &text[end..], &mut trial) {
                    *caps = trial;
                    return true;
                }
            }
            false
        }
        fixed => {
            let (width, shape) = fixed_width(fixed).expect("fixed-width token");
            if text.len() < width || !text.is_char_boundary(width) {
                return false;
            }
            let (head, tail) = text.split_at(width);
            if !shape_matches(head, shape) {
                return false;
            }
            let mut trial = caps.clone();
            let slot = match fixed {
                Token::Year => &mut trial.year,
                Token::Month => &mut trial.month,
                Token::Day => &mut trial.day,
                Token::Date => &mut trial.date,
                Token::Time => &mut trial.time,
                Token::Seq => &mut trial.seq,
                Token::Id => &mut trial.id,
                _ => unreachable!(),
            };
            if slot.as_deref().is_some_and(|prev| prev != head) {
                return false;
            }
            *slot = Some(head.to_string());
            if match_tokens(rest, tail, &mut trial) {
                *caps = trial;
                true
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> MailId {
        "2030-01-02_10-20-30_0042".parse().unwrap()
    }

    #[test]
    fn renders_default_layout() {
        let l = Layout::parse(DEFAULT_LAYOUT).unwrap();
        assert_eq!(
            l.render(&id(), "scan.pdf"),
            PathBuf::from("2030/[2030-01-02] [10-20-30] [0042] scan.pdf")
        );
        assert_eq!(l.depth(), 2);
    }

    #[test]
    fn renders_custom_layout() {
        let l = Layout::parse("archive-{year}/{month}/{id}-{stem}.{ext}").unwrap();
        assert_eq!(
            l.render(&id(), "scan.pdf"),
            PathBuf::from("archive-2030/01/2030-01-02_10-20-30_0042-scan.pdf")
        );
        assert_eq!(
            l.match_path(std::path::Path::new(
                "archive-2030/01/2030-01-02_10-20-30_0042-scan.pdf"
            )),
            Some(id())
        );
        assert_eq!(
            l.match_file_name("2030-01-02_10-20-30_0042-scan.pdf"),
            None,
            "a multi-component layout matches whole relative paths only"
        );
    }

    #[test]
    fn matches_default_and_legacy_names() {
        let l = Layout::parse(DEFAULT_LAYOUT).unwrap();
        assert_eq!(
            l.match_path(std::path::Path::new(
                "2030/[2030-01-02] [10-20-30] [0042] scan_0002.pdf"
            )),
            Some(id())
        );
        assert_eq!(
            l.match_path(std::path::Path::new(
                "2030/[2030-01-02] [10-20-30] [0042] a [b] c.pdf"
            )),
            Some(id())
        );
        assert_eq!(l.match_path(std::path::Path::new("2030/Scans.zip")), None);
        assert_eq!(
            l.match_path(std::path::Path::new(
                "2030/[2030-01-02] [10-20-30] scan.eml"
            )),
            None
        );
        let legacy = Layout::parse(LEGACY_FILE_PATTERN).unwrap();
        assert_eq!(
            legacy.match_file_name("[2030-01-02] [10-20-30] [0042] x.pdf"),
            Some(id())
        );
    }

    #[test]
    fn matches_split_date() {
        let l = Layout::parse("{year}{month}{day}-{time}-{seq} {filename}").unwrap();
        let name = "20300102-10-20-30-0042 scan.pdf";
        assert_eq!(l.render(&id(), "scan.pdf"), PathBuf::from(name));
        assert_eq!(l.match_file_name(name), Some(id()));
    }

    #[test]
    fn any_seq_patterns_match_every_sequence_number() {
        let l = Layout::parse("Scans-{year}/[{date}] [{time}] [{seq}] {filename}").unwrap();
        let pattern = l.render_any_seq(&id(), "scan.pdf");
        let dir = pattern.parent().unwrap().to_str().unwrap();
        assert_eq!(dir, "Scans-2030");
        assert!(!Layout::has_wildcard(dir));
        let last = pattern.file_name().unwrap().to_str().unwrap();
        assert!(Layout::has_wildcard(last));
        assert!(Layout::matches(
            last,
            "[2030-01-02] [10-20-30] [0042] scan.pdf"
        ));
        assert!(Layout::matches(
            last,
            "[2030-01-02] [10-20-30] [0007] scan.pdf"
        ));
        assert!(!Layout::matches(
            last,
            "[2030-01-02] [10-20-31] [0042] scan.pdf"
        ));
        assert!(!Layout::matches(
            last,
            "[2030-01-02] [10-20-30] [0042] scan2.pdf"
        ));
        assert!(!Layout::matches(
            last,
            "[2030-01-02] [10-20-30] [00a2] scan.pdf"
        ));
        let by_id = Layout::parse("{id} {filename}").unwrap();
        let p = by_id.render_any_seq(&id(), "a.pdf");
        assert!(Layout::matches(
            p.to_str().unwrap(),
            "2030-01-02_10-20-30_0099 a.pdf"
        ));
        let legacy: MailId = "2030-01-02_10-20-30".parse().unwrap();
        assert_eq!(
            l.render(&legacy, "a.pdf"),
            PathBuf::from("Scans-2030/[2030-01-02] [10-20-30] [0000] a.pdf")
        );
    }

    #[test]
    fn date_in_directories_is_unique() {
        let l = Layout::parse("{year}/{month}/{day}/[{time}] [{seq}] {filename}").unwrap();
        assert!(l.is_unique());
        let rel = l.render(&id(), "scan.pdf");
        assert_eq!(rel, PathBuf::from("2030/01/02/[10-20-30] [0042] scan.pdf"));
        assert_eq!(l.match_path(&rel), Some(id()));
        assert_eq!(
            l.match_path(std::path::Path::new("[10-20-30] [0042] scan.pdf")),
            None
        );
        let scans = Layout::parse("Scans-{year}/[{date}] [{time}] [{seq}] {filename}").unwrap();
        assert_eq!(scans.match_path(&scans.render(&id(), "a.pdf")), Some(id()));
    }

    #[test]
    fn ambiguous_layouts_only_when_allowed() {
        for ambiguous in [
            "{filename}",
            "Scans-{year}/{filename}",
            "[{date}] [{time}] {filename}",
        ] {
            let err = Layout::parse(ambiguous).unwrap_err();
            assert!(err.contains("unique"), "{err}");
            let l = Layout::parse_allow_ambiguous(ambiguous).unwrap();
            assert!(!l.is_unique());
            assert_eq!(l.match_path(&l.render(&id(), "scan.pdf")), None);
        }
        assert!(Layout::parse_allow_ambiguous("{year}/{filename}/{seq}").is_err());
    }

    #[test]
    fn rejects_bad_layouts() {
        for bad in [
            "{filename}",
            "{year}/{filename}/{seq}",
            "[{date}] [{time}] {filename}",
            "../{id} {filename}",
            "{id} {nope}",
            "{id} {filename",
            "{id} {filename} {filename}",
            "a//{id} {filename}",
        ] {
            assert!(Layout::parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
