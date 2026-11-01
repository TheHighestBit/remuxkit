use std::fmt;

use remuxkit_core::languages::{ALL, find};

/// Region and script variants worth offering
const VARIANTS: &[(&str, &str)] = &[
    ("en-US", "English (US)"),
    ("en-GB", "English (UK)"),
    ("es-ES", "Spanish (Spain)"),
    ("es-419", "Spanish (LatAm)"),
    ("es-MX", "Spanish (Mexico)"),
    ("pt-BR", "Portuguese (BR)"),
    ("pt-PT", "Portuguese (PT)"),
    ("fr-CA", "French (Canada)"),
    ("zh-Hans", "Chinese (Simp.)"),
    ("zh-Hant", "Chinese (Trad.)"),
    ("sr-Latn", "Serbian (Latin)"),
    ("sr-Cyrl", "Serbian (Cyril.)"),
];

/// One entry of the picker's list
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub tag: String,
    pub name: String,
}

impl Entry {
    /// The tag alone, what a closed box shows
    pub fn bare(tag: &str) -> Entry {
        Entry {
            tag: tag.to_owned(),
            name: String::new(),
        }
    }
}

/// Tag first so a cut-off entry still shows it; also what the picker's
/// search matches against
impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.name.is_empty() {
            f.write_str(&self.tag)
        } else {
            write!(f, "{} \u{b7} {}", self.tag, self.name)
        }
    }
}

/// The picker's list: every language, the common variants, and whatever
/// other tags the open file uses, so any tag a row shows can be picked
/// for another. `und` first, then by name, so variants follow their base
pub fn entries(file_tags: &[String]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = ALL
        .iter()
        .map(|l| Entry {
            tag: l.tag.to_owned(),
            name: l.name.to_owned(),
        })
        .chain(VARIANTS.iter().map(|&(tag, name)| Entry {
            tag: tag.to_owned(),
            name: name.to_owned(),
        }))
        .collect();

    for tag in file_tags {
        if !entries.iter().any(|e| &e.tag == tag) {
            entries.push(Entry {
                tag: tag.clone(),
                name: describe(tag),
            });
        }
    }

    entries.sort_by(|a, b| {
        (a.tag != "und", a.name.to_lowercase()).cmp(&(b.tag != "und", b.name.to_lowercase()))
    });
    entries
}

/// `entries`, with those that best fit what is typed first: the tag
/// itself, then tags and names that start with it, then the rest in their
/// order. Among the matches, languages with a two-letter code come first.
/// The picker's search keeps that order, and Enter takes the first
pub fn ranked(file_tags: &[String], typed: &str) -> Vec<Entry> {
    let typed = typed.trim().to_lowercase();
    let rank = |entry: &Entry| {
        let tag = entry.tag.to_lowercase();
        let name = entry.name.to_lowercase();
        let word_starts = name
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.starts_with(&typed));
        let rank = match () {
            _ if typed.is_empty() => 4,
            _ if tag == typed => 0,
            _ if tag.starts_with(&typed) => 1,
            _ if name.starts_with(&typed) => 2,
            _ if word_starts => 3,
            _ => 4,
        };
        // the codes ISO 639-1 gave two letters are the languages most files use
        let three_letter = tag
            .split('-')
            .next()
            .is_some_and(|primary| primary.len() == 3);
        (rank != 0, rank == 4, rank != 4 && three_letter, rank)
    };

    let mut entries = entries(file_tags);
    entries.sort_by_key(rank);
    entries
}

/// A name for a tag the table does not list: the base language's name
/// with the rest of the tag in brackets, `bg-BG` → `Bulgarian (BG)`
fn describe(tag: &str) -> String {
    let (primary, rest) = tag.split_once('-').unwrap_or((tag, ""));
    let base = find(primary).map_or(primary, |l| l.name);
    if rest.is_empty() {
        base.to_owned()
    } else {
        format!("{base} ({rest})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_tag_comes_before_names_that_hold_it() {
        let tags = |typed: &str| -> Vec<String> {
            ranked(&[], typed)
                .into_iter()
                .take(3)
                .map(|e| e.tag)
                .collect()
        };
        assert_eq!(tags("fr"), ["fr", "fr-CA", "fy"], "not af, Afrikaans");
        assert_eq!(tags("ger")[0], "de", "German by its name");
        assert_eq!(tags("Ch"), ["ch", "ce", "zh"], "not chr, chy or chb");
        assert_eq!(tags("Ma"), ["mk", "mg", "ms"], "not mad, mag or mai");
        assert_eq!(tags("haw")[0], "haw", "an exact three-letter tag");
        assert_eq!(
            ranked(&[], "")[0].tag,
            "und",
            "nothing typed keeps the order"
        );
    }

    #[test]
    fn the_list_offers_what_the_file_uses() {
        let list = entries(&["bg-BG".to_owned(), "es-419".to_owned(), "en".to_owned()]);
        assert_eq!(list[0].tag, "und", "und stays first");
        let find = |tag: &str| list.iter().find(|e| e.tag == tag).map(|e| e.name.as_str());
        assert_eq!(
            find("bg-BG"),
            Some("Bulgarian (BG)"),
            "named after its base"
        );
        assert_eq!(
            find("es-419"),
            Some("Spanish (LatAm)"),
            "a variant keeps its own name"
        );
        assert_eq!(
            list.iter().filter(|e| e.tag == "en").count(),
            1,
            "no duplicates"
        );

        let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
        let spanish = names.iter().position(|n| *n == "Spanish").unwrap();
        assert_eq!(
            names[spanish + 1],
            "Spanish (LatAm)",
            "variants follow their base"
        );
    }
}
