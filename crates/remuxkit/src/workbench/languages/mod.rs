use std::fmt;

mod table;

/// A language a track can be tagged with: the BCP 47 tag mkvmerge writes
/// to LanguageIETF (ISO 639-1 where one exists), the name people search
/// by, and the ISO 639-2/3 codes older files carry in their Language
/// element (`ger` and `deu` both mean `de`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    pub tag: &'static str,
    pub name: &'static str,
    iso2: &'static str,
    iso3: &'static str,
}

/// The language behind an ISO 639 code of any length, or a BCP 47 tag's
/// primary subtag
fn find(code: &str) -> Option<&'static Language> {
    table::ALL
        .iter()
        .find(|l| l.tag == code || l.iso2 == code || l.iso3 == code)
}

/// The tag for an ISO 639 code of any length, so tracks tagged `eng`
/// (no LanguageIETF element) read the same as ones tagged `en`.
pub fn tag_for(code: &str) -> &str {
    find(code).map_or(code, |l| l.tag)
}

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

/// Tag first so a cut-off entry still shows it; also what the picker's
/// search matches against
impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} \u{b7} {}", self.tag, self.name)
    }
}

/// The picker's list: every language, the common variants, and whatever
/// other tags the open file uses, so any tag a row shows can be picked
/// for another. `und` first, then by name, so variants follow their base
pub fn entries(file_tags: &[String]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = table::ALL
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
    fn iso_codes_normalise_to_the_tag() {
        assert_eq!(tag_for("eng"), "en");
        assert_eq!(tag_for("ger"), "de");
        assert_eq!(tag_for("deu"), "de", "terminology code too");
        assert_eq!(tag_for("und"), "und");
        assert_eq!(tag_for("xyz"), "xyz", "unknown passes through");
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
