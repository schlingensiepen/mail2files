//! File layout templates such as `{year}/[{date}] [{time}.{ms}] {filename}`.
//!
//! A layout turns a mail id and an attachment name into a path relative to
//! the target root. Date and time are the local time of acceptance (system
//! time zone), `{ms}` its milliseconds, `{hash}` the first 8 hex digits of
//! the SHA-256 of the mail. A layout must contain all of them (or `{id}`):
//! then a name never stands for two different mails, whatever the clock
//! does.

use std::path::PathBuf;

use crate::mail::MailId;

/// The default layout for directory targets.
pub const DEFAULT_LAYOUT: &str = "{year}/[{date}] [{time}.{ms}] [{hash}] {filename}";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Lit(String),
    Year,
    Month,
    Day,
    Date,
    Time,
    Ms,
    Hash,
    Id,
    Filename,
    Stem,
    Ext,
}

/// A parsed layout template.
///
/// Placeholders: `{year}`, `{month}`, `{day}`, `{date}` (`YYYY-MM-DD`),
/// `{time}` (`HH-MM-SS`), `{ms}` (`mmm`), `{hash}` (`hhhhhhhh`), `{id}`,
/// `{filename}`, `{stem}` and `{ext}`. Path components are separated by
/// `/`. The last component must contain the file name. The whole relative
/// path must identify the mail: `{id}`, or the date (`{date}` or `{year}`,
/// `{month}` and `{day}`), `{time}`, `{ms}` and `{hash}`, in any component.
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
                 or the date ({{date}} or {{year}}, {{month}} and {{day}}), {{time}}, {{ms}} \
                 and {{hash}}"
            ));
        }
        Ok(layout)
    }

    /// Parses a template that may produce the same name for different
    /// mails. Check [`Layout::is_unique`].
    pub fn parse_allow_ambiguous(source: &str) -> Result<Self, String> {
        Self::parse_any(source)
    }

    fn parse_any(source: &str) -> Result<Self, String> {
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
        layout.unique = layout.has(&Token::Id)
            || (layout.has_date()
                && layout.has(&Token::Time)
                && layout.has(&Token::Ms)
                && layout.has(&Token::Hash));
        Ok(layout)
    }

    /// Whether every mail gets its own names.
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    /// The template text.
    pub fn source(&self) -> &str {
        &self.source
    }

    fn has(&self, token: &Token) -> bool {
        self.components.iter().any(|c| c.contains(token))
    }

    fn has_date(&self) -> bool {
        self.has(&Token::Date)
            || (self.has(&Token::Year) && self.has(&Token::Month) && self.has(&Token::Day))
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
        // Attachments of one mail differ in their full names only; `a.pdf`
        // and `a.png` must not meet under one name.
        if last.contains(&Token::Stem) && !last.contains(&Token::Ext) {
            return Err(format!(
                "layout {:?}: {{stem}} needs {{ext}} in the file name",
                self.source
            ));
        }
        Ok(())
    }

    /// Renders the relative path for an attachment of mail `id`.
    pub fn render(&self, id: &MailId, filename: &str) -> PathBuf {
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
                    Token::Ms => text.push_str(&id.millis_text()),
                    Token::Hash => text.push_str(&id.hash_text()),
                    Token::Id => text.push_str(&id.to_string()),
                    Token::Filename => text.push_str(filename),
                    Token::Stem => text.push_str(stem),
                    Token::Ext => text.push_str(ext),
                }
            }
            path.push(text);
        }
        path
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
            "ms" => Token::Ms,
            "hash" => Token::Hash,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> MailId {
        "2030-01-02_10-20-30.042Z_0badcafe".parse().unwrap()
    }

    #[test]
    fn renders_default_layout() {
        let l = Layout::parse(DEFAULT_LAYOUT).unwrap();
        assert_eq!(
            l.render(&id(), "scan.pdf"),
            PathBuf::from("2030/[2030-01-02] [10-20-30.042] [0badcafe] scan.pdf")
        );
    }

    #[test]
    fn renders_custom_layouts() {
        let l = Layout::parse("archive-{year}/{month}/{id}-{stem}.{ext}").unwrap();
        assert_eq!(
            l.render(&id(), "scan.pdf"),
            PathBuf::from("archive-2030/01/2030-01-02_10-20-30.042Z_0badcafe-scan.pdf")
        );
        let l = Layout::parse("{year}{month}{day}-{time}-{ms}-{hash} {filename}").unwrap();
        assert_eq!(
            l.render(&id(), "scan.pdf"),
            PathBuf::from("20300102-10-20-30-042-0badcafe scan.pdf")
        );
        let l = Layout::parse("{year}/{month}/{day}/[{time}.{ms}] [{hash}] {filename}").unwrap();
        assert!(l.is_unique(), "the date may sit in directories");
        assert_eq!(
            l.render(&id(), "scan.pdf"),
            PathBuf::from("2030/01/02/[10-20-30.042] [0badcafe] scan.pdf")
        );
    }

    #[test]
    fn ambiguous_layouts_only_when_allowed() {
        for ambiguous in [
            "{filename}",
            "Scans-{year}/{filename}",
            "[{date}] [{time}] {filename}",
            "[{date}] [{ms}] {filename}",
            "[{date}] [{time}.{ms}] {filename}",
            "[{date}] [{time}] [{hash}] {filename}",
        ] {
            let err = Layout::parse(ambiguous).unwrap_err();
            assert!(err.contains("unique"), "{err}");
            let l = Layout::parse_allow_ambiguous(ambiguous).unwrap();
            assert!(!l.is_unique());
        }
        assert!(Layout::parse_allow_ambiguous("{year}/{filename}/{ms}").is_err());
    }

    #[test]
    fn rejects_bad_layouts() {
        for bad in [
            "{filename}",
            "{year}/{filename}/{ms}",
            "[{date}] [{time}] [{seq}] {filename}",
            "../{id} {filename}",
            "{id} {nope}",
            "{id} {filename",
            "{id} {filename} {filename}",
            "a//{id} {filename}",
            "{id} {stem}",
        ] {
            assert!(Layout::parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
