mod table;

pub use table::ALL;

/// A language a track can be tagged with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    /// The BCP 47 tag mkvmerge writes to LanguageIETF
    pub tag: &'static str,
    /// The name people search by, e.g. "German"
    pub name: &'static str,
    /// The ISO 639-2/3 codes older files carry in their Language element
    iso2: &'static str,
    /// The ISO 639-3 code, which is the same as iso2 for most languages
    iso3: &'static str,
}

/// The language behind an ISO 639 code of any length, or a BCP 47 tag's
/// primary subtag; case does not matter
pub fn find(code: &str) -> Option<&'static Language> {
    ALL.iter().find(|l| {
        [l.tag, l.iso2, l.iso3]
            .iter()
            .any(|c| c.eq_ignore_ascii_case(code))
    })
}

/// The tag for an ISO 639 code of any length, so tracks tagged `eng`
/// (no LanguageIETF element) read the same as ones tagged `en`
pub fn tag_for(code: &str) -> &str {
    find(code).map_or(code, |l| l.tag)
}

/// Whether two tags name the same language: `ger`, `deu`, `de` and `DE`
/// all agree, `de` and `de-AT` do not. mkvmerge normalizes case ("en-us"
/// comes back as "en-US"), so case never counts. It also writes a tag in
/// its canonical form, so `deu-DE` and `de-DE` agree too
pub fn is_same(a: &str, b: &str) -> bool {
    canonical(a).eq_ignore_ascii_case(&canonical(b))
}

/// The two-letter codes ISO 639-1 withdrew that mkvmerge still takes,
/// with the codes that replaced them
const WITHDRAWN: &[(&str, &str)] = &[("iw", "he")];

/// Tags BCP 47 registered whole, with the tags mkvmerge writes for them
const WHOLE: &[(&str, &str)] = &[
    ("zh-min-nan", "nan"),
    ("art-lojban", "jbo"),
    ("en-GB-oed", "en-GB-oxendict"),
];

/// `tag` as mkvmerge writes it back. An extended language subtag stands
/// for the whole language, so `zh-yue` is `yue`. A primary subtag with a
/// two-letter code takes it, so `deu-DE` is `de-DE`. A withdrawn code
/// takes the code that replaced it
pub fn canonical(tag: &str) -> String {
    if let Some((_, written)) = WHOLE
        .iter()
        .find(|(whole, _)| whole.eq_ignore_ascii_case(tag))
    {
        return (*written).to_owned();
    }

    let mut subtags: Vec<&str> = tag.split('-').collect();
    // in the private-use `x-abc`, `abc` is no extended language subtag
    let language = (2..=3).contains(&subtags[0].len());
    let extended = language
        && subtags
            .get(1)
            .is_some_and(|s| s.len() == 3 && s.chars().all(|c| c.is_ascii_alphabetic()));
    if extended {
        subtags.remove(0);
    }

    let primary = subtags[0];
    let replaced = WITHDRAWN
        .iter()
        .find(|(old, _)| old.eq_ignore_ascii_case(primary))
        .map(|(_, new)| *new);
    subtags[0] = replaced.unwrap_or_else(|| tag_for(primary));

    subtags.join("-")
}

/// Whether `tag` is a BCP 47 tag mkvmerge takes. A two-letter primary
/// subtag must be an ISO 639-1 code. The table holds no three-letter
/// codes, so a three-letter primary subtag is checked for its form alone.
/// So are the subtags after it. A private-use tag starts with `x-`
pub fn is_valid_tag(tag: &str) -> bool {
    let mut subtags = tag.split('-');
    let primary = subtags.next().unwrap_or_default();
    let two_letter = |code: &str| {
        let withdrawn = WITHDRAWN
            .iter()
            .any(|(old, _)| old.eq_ignore_ascii_case(code));
        withdrawn || ALL.iter().any(|l| l.tag.eq_ignore_ascii_case(code))
    };
    let known = match primary.len() {
        1 => matches!(primary, "x" | "X") && tag.len() > 2,
        2 => two_letter(primary),
        3 => primary.chars().all(|c| c.is_ascii_alphabetic()),
        _ => false,
    };

    known
        && subtags
            .all(|s| (1..=8).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_mkvmerge_takes() {
        for tag in [
            "en",
            "EN",
            "en-US",
            "es-419",
            "zh-Hant-HK",
            "sr-Latn",
            "khk-Cyrl",
            "und",
            "ger",
            "iw",
            "x-private",
        ] {
            assert!(is_valid_tag(tag), "{tag}");
        }
        for tag in [
            "",
            "xx",
            "english",
            "fr_CA",
            "en-",
            "-en",
            "en--US",
            "e",
            "x",
            "in",
            "i-klingon",
        ] {
            assert!(!is_valid_tag(tag), "{tag}");
        }
    }

    #[test]
    fn tags_read_as_mkvmerge_writes_them() {
        assert_eq!(canonical("deu-DE"), "de-DE");
        assert_eq!(canonical("zh-yue"), "yue");
        assert_eq!(canonical("zh-cmn-Hans"), "cmn-Hans");
        assert_eq!(canonical("iw"), "he");
        assert_eq!(canonical("es-419"), "es-419");
        assert_eq!(canonical("x-abc"), "x-abc", "private use");
        assert_eq!(canonical("zh-min-nan"), "nan");
        assert!(is_same("fre-CA", "fr-CA"));
        assert!(is_same("sgn-ase", "ase"));
    }

    #[test]
    fn iso_codes_normalise_to_the_tag() {
        assert_eq!(tag_for("eng"), "en");
        assert_eq!(tag_for("ger"), "de");
        assert_eq!(tag_for("deu"), "de", "terminology code too");
        assert_eq!(tag_for("ENG"), "en", "case does not matter");
        assert_eq!(tag_for("und"), "und");
        assert_eq!(tag_for("xyz"), "xyz", "unknown passes through");
        assert_eq!(tag_for("en-US"), "en-US", "subtags pass through");
    }

    #[test]
    fn same_language_across_forms() {
        for (a, b) in [
            ("ger", "de"),
            ("deu", "ger"),
            ("de", "DE"),
            ("en-us", "en-US"),
            ("und", "und"),
            ("xyz", "XYZ"),
        ] {
            assert!(is_same(a, b) && is_same(b, a), "{a} vs {b}");
        }

        for (a, b) in [
            ("de", "de-AT"),
            ("en", "en-US"),
            ("eng", "ger"),
            ("xyz", "abc"),
        ] {
            assert!(!is_same(a, b) && !is_same(b, a), "{a} vs {b}");
        }
    }
}
