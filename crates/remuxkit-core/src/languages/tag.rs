use std::cmp::Ordering;
use std::fmt::{self, Write as _};

use super::subtag_registry::{
    EXTLANGS, GRANDFATHERED, LANGUAGES, LOCAL_USE, REGION_NUMBERS, REGION_REPLACEMENTS, REGIONS,
    REPLACEMENTS, SCRIPTS, VARIANTS,
};
use super::{ALL, find};

/// Withdrawn ISO 639 codes that read as the codes that replaced them.
/// mkvmerge takes these and refuses `in`, `ji`, `jw` and `mo`
const WITHDRAWN: &[(&str, &str)] = &[("iw", "he"), ("mol", "ro"), ("scc", "sr"), ("scr", "hr")];

const EXTENSIONS: &[char] = &['t', 'u'];

/// Why a tag is no BCP 47 tag of registered subtags
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize)]
pub enum TagError {
    #[error("must be written like a BCP 47 tag")]
    Malformed,

    #[error("`{0}` is not an ISO 639 language")]
    UnknownLanguage(String),

    #[error("`{0}` is not an extended language subtag")]
    UnknownExtlang(String),

    #[error("`{extlang}` must follow `{prefix}`")]
    ExtlangAfterOtherLanguage {
        extlang: String,
        prefix: &'static str,
    },

    #[error("`{0}` is not an ISO 15924 script")]
    UnknownScript(String),

    #[error("`{0}` is not an ISO 3166-1 or UN M.49 region")]
    UnknownRegion(String),

    #[error("`{0}` is not a registered variant")]
    UnknownVariant(String),

    #[error("the variant `{0}` appears twice")]
    RepeatedVariant(String),

    #[error("`{0}` is not a registered extension")]
    UnknownExtension(char),

    #[error("the extension `{0}` appears twice")]
    RepeatedExtension(char),
}

/// A BCP 47 tag whose subtags are all registered, in its canonical form
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageTag {
    /// Empty in a private-use tag and a grandfathered one
    language: &'static str,
    script: Option<&'static str>,
    region: Option<&'static str>,
    variants: Vec<&'static str>,
    /// Each with its singleton first, `u-ca-gregory`
    extensions: Vec<String>,
    private_use: Vec<String>,
    /// A grandfathered tag without a preferred value, as the registry spells
    /// it
    grandfathered: Option<&'static str>,
}

/// The subtags of a preferred value or of the pattern it replaces. Each is
/// in its canonical case
#[derive(Debug, Clone, Copy)]
pub struct Subtags {
    language: &'static str,
    script: Option<&'static str>,
    region: Option<&'static str>,
    variants: &'static [&'static str],
}

impl Subtags {
    pub const fn of(language: &'static str) -> Subtags {
        Subtags {
            language,
            script: None,
            region: None,
            variants: &[],
        }
    }

    pub const fn script(self, script: &'static str) -> Subtags {
        Subtags {
            script: Some(script),
            ..self
        }
    }

    pub const fn region(self, region: &'static str) -> Subtags {
        Subtags {
            region: Some(region),
            ..self
        }
    }

    pub const fn variants(self, variants: &'static [&'static str]) -> Subtags {
        Subtags { variants, ..self }
    }
}

/// A tag's subtags by their form alone, as RFC 5646 lays them out. They
/// borrow the tag in lowercase
#[derive(Default)]
struct Parts<'a> {
    language: &'a str,
    extlang: Option<&'a str>,
    script: Option<&'a str>,
    region: Option<&'a str>,
    variants: Vec<&'a str>,
    extensions: Vec<String>,
    private_use: Vec<&'a str>,
}

impl LanguageTag {
    /// Checks `tag` against the registries and puts it in its canonical form.
    /// Each subtag must be in ISO 639, ISO 15924, ISO 3166-1, UN M.49 or the
    /// IANA registry. A three-letter language code takes its two-letter twin.
    /// The registry's preferred values replace deprecated subtags. Case does
    /// not matter
    pub fn parse(tag: &str) -> Result<LanguageTag, TagError> {
        let grandfathered = GRANDFATHERED
            .iter()
            .find(|(registered, _)| registered.eq_ignore_ascii_case(tag));
        if let Some(&(registered, preferred)) = grandfathered {
            if preferred.is_empty() {
                return Ok(LanguageTag {
                    language: "",
                    script: None,
                    region: None,
                    variants: Vec::new(),
                    extensions: Vec::new(),
                    private_use: Vec::new(),
                    grandfathered: Some(registered),
                });
            }

            return LanguageTag::parse(preferred);
        }

        let lowercase = tag.to_ascii_lowercase();
        let mut parsed = LanguageTag::from_parts(split(&lowercase)?)?;
        parsed.make_canonical();
        Ok(parsed)
    }

    /// The ISO 639-2/B code for the legacy Language element. An extended
    /// language takes its macrolanguage's code, so `yue` takes `chi`. Other
    /// languages ISO 639-2 leaves out take `und`
    pub fn legacy_code(&self) -> &'static str {
        let iso2 = |tag: &str| {
            ALL.iter()
                .find(|l| l.tag == tag && !l.iso2.is_empty())
                .map(|l| l.iso2)
        };
        if let Some(code) = iso2(self.language) {
            return code;
        }

        if (LOCAL_USE.0..=LOCAL_USE.1).contains(&self.language) {
            return self.language;
        }

        let macrolanguage = extlang_prefix(self.language).and_then(iso2);
        macrolanguage.unwrap_or("und")
    }

    /// Finds each part in its registry. A three-letter language code takes
    /// its two-letter twin, and an extended language takes the primary
    /// subtag's place
    fn from_parts(parts: Parts) -> Result<LanguageTag, TagError> {
        let mut language = "";
        if !parts.language.is_empty() {
            language = primary_language(parts.language)?;
        }

        if let Some(extlang) = parts.extlang {
            let (registered, prefix) = EXTLANGS
                .binary_search_by(|(e, _)| e.cmp(&extlang))
                .map(|at| EXTLANGS[at])
                .map_err(|_| TagError::UnknownExtlang(extlang.to_owned()))?;
            if prefix != language {
                return Err(TagError::ExtlangAfterOtherLanguage {
                    extlang: extlang.to_owned(),
                    prefix,
                });
            }

            language = registered;
        }

        let script = match parts.script {
            Some(script) => Some(registered_script(script)?),
            None => None,
        };
        let region = match parts.region {
            Some(region) => Some(registered_region(region)?),
            None => None,
        };

        let mut variants: Vec<&'static str> = Vec::new();
        for variant in parts.variants {
            let at = VARIANTS
                .binary_search(&variant)
                .map_err(|_| TagError::UnknownVariant(variant.to_owned()))?;
            if variants.contains(&VARIANTS[at]) {
                return Err(TagError::RepeatedVariant(variant.to_owned()));
            }

            variants.push(VARIANTS[at]);
        }

        let mut singletons = Vec::new();
        for singleton in parts.extensions.iter().filter_map(|e| e.chars().next()) {
            if !EXTENSIONS.contains(&singleton) {
                return Err(TagError::UnknownExtension(singleton));
            }

            if singletons.contains(&singleton) {
                return Err(TagError::RepeatedExtension(singleton));
            }

            singletons.push(singleton);
        }

        Ok(LanguageTag {
            language,
            script,
            region,
            variants,
            extensions: parts.extensions,
            private_use: parts.private_use.into_iter().map(str::to_owned).collect(),
            grandfathered: None,
        })
    }

    /// Applies the registry's preferred values until none matches, and sorts
    /// the extensions by singleton
    fn make_canonical(&mut self) {
        // a replaced region can complete a pattern, so passes repeat. The
        // registry needs two at most
        for _ in 0..4 {
            let before = self.clone();
            let replaced = self
                .region
                .and_then(|region| REGION_REPLACEMENTS.iter().find(|(old, _)| *old == region));
            if let Some(&(_, new)) = replaced {
                self.region = Some(new);
            }

            for (pattern, replacement) in REPLACEMENTS {
                if self.has(pattern) {
                    self.replace(pattern, replacement);
                }
            }

            if *self == before {
                break;
            }
        }

        self.extensions.sort_by_key(|e| e.chars().next());
    }

    /// Whether the tag has every subtag `pattern` has. Variants count as a
    /// whole list
    fn has(&self, pattern: &Subtags) -> bool {
        pattern.language == self.language
            && pattern.script.is_none_or(|s| self.script == Some(s))
            && pattern.region.is_none_or(|r| self.region == Some(r))
            && (pattern.variants.is_empty() || pattern.variants == self.variants.as_slice())
    }

    /// Drops the subtags `pattern` has, then takes the subtags `replacement`
    /// has
    fn replace(&mut self, pattern: &Subtags, replacement: &Subtags) {
        if pattern.script.is_some() {
            self.script = None;
        }

        if pattern.region.is_some() {
            self.region = None;
        }

        if !pattern.variants.is_empty() {
            self.variants.clear();
        }

        self.language = replacement.language;
        self.script = replacement.script.or(self.script);
        self.region = replacement.region.or(self.region);
        if !replacement.variants.is_empty() {
            self.variants = replacement.variants.to_vec();
        }
    }
}

/// The tag as a track's entry stores it: its ISO 639-2 code in the legacy
/// Language element, and the tag itself in LanguageBCP47
impl From<&LanguageTag> for crate::matroska::Language {
    fn from(tag: &LanguageTag) -> crate::matroska::Language {
        crate::matroska::Language {
            iso_639_2: tag.legacy_code().to_owned(),
            bcp47: tag.to_string(),
        }
    }
}

impl fmt::Display for LanguageTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(tag) = self.grandfathered {
            return f.write_str(tag);
        }

        let private_use = (!self.private_use.is_empty()).then_some("x");
        let parts = (!self.language.is_empty())
            .then_some(self.language)
            .into_iter()
            .chain(self.script)
            .chain(self.region)
            .chain(self.variants.iter().copied())
            .chain(self.extensions.iter().map(String::as_str))
            .chain(private_use)
            .chain(self.private_use.iter().map(String::as_str));
        for (i, part) in parts.enumerate() {
            if i > 0 {
                f.write_char('-')?;
            }

            f.write_str(part)?;
        }

        Ok(())
    }
}

/// `tag`'s parts by their form alone. `tag` is in lowercase
fn split(tag: &str) -> Result<Parts<'_>, TagError> {
    let well_formed = tag
        .split('-')
        .all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()));
    if !well_formed {
        return Err(TagError::Malformed);
    }

    let mut subtags = tag.split('-').peekable();
    let mut parts = Parts::default();
    let language = subtags.next().unwrap_or_default();
    let alphabetic = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
    let numeric = |s: &str| s.bytes().all(|b| b.is_ascii_digit());

    if language == "x" {
        parts.private_use = subtags.collect();
        if parts.private_use.is_empty() {
            return Err(TagError::Malformed);
        }

        return Ok(parts);
    }

    match language.len() {
        _ if !alphabetic(language) => return Err(TagError::Malformed),
        2 | 3 => parts.language = language,
        // four letters are reserved, five to eight name no ISO 639 language
        4..=8 => return Err(TagError::UnknownLanguage(language.to_owned())),
        _ => return Err(TagError::Malformed),
    }

    parts.extlang = subtags.next_if(|s| s.len() == 3 && alphabetic(s));
    parts.script = subtags.next_if(|s| s.len() == 4 && alphabetic(s));
    parts.region =
        subtags.next_if(|s| (s.len() == 2 && alphabetic(s)) || (s.len() == 3 && numeric(s)));
    while let Some(variant) =
        subtags.next_if(|s| s.len() >= 5 || (s.len() == 4 && s.as_bytes()[0].is_ascii_digit()))
    {
        parts.variants.push(variant);
    }

    while let Some(singleton) = subtags.next_if(|s| s.len() == 1 && *s != "x") {
        let mut extension = vec![singleton];
        while let Some(subtag) = subtags.next_if(|s| s.len() >= 2) {
            extension.push(subtag);
        }

        if extension.len() == 1 {
            return Err(TagError::Malformed);
        }

        parts.extensions.push(extension.join("-"));
    }

    if subtags.next_if_eq(&"x").is_some() {
        parts.private_use = subtags.by_ref().collect();
        if parts.private_use.is_empty() {
            return Err(TagError::Malformed);
        }
    }

    if subtags.next().is_some() {
        return Err(TagError::Malformed);
    }

    Ok(parts)
}

/// The primary subtag for an ISO 639 code: its two-letter twin when it has
/// one
fn primary_language(code: &str) -> Result<&'static str, TagError> {
    let code = WITHDRAWN
        .iter()
        .find(|(old, _)| *old == code)
        .map_or(code, |(_, new)| new);
    if let Some(language) = find(code) {
        return Ok(language.tag);
    }

    LANGUAGES
        .binary_search(&code)
        .map(|at| LANGUAGES[at])
        .map_err(|_| TagError::UnknownLanguage(code.to_owned()))
}

/// The primary subtag an extended language subtag needs, `zh` for `yue`
fn extlang_prefix(extlang: &str) -> Option<&'static str> {
    let at = EXTLANGS.binary_search_by(|(e, _)| e.cmp(&extlang)).ok()?;
    Some(EXTLANGS[at].1)
}

/// The registry's spelling of a script given in lowercase
fn registered_script(script: &str) -> Result<&'static str, TagError> {
    match SCRIPTS.binary_search_by(|s| cmp_ignore_case(s, script)) {
        Ok(at) => Ok(SCRIPTS[at]),
        Err(_) => {
            let mut shown = script.to_owned();
            shown[..1].make_ascii_uppercase();
            Err(TagError::UnknownScript(shown))
        }
    }
}

/// The canonical spelling of a region given in lowercase. A UN M.49 number
/// of a country becomes its alpha-2 code
fn registered_region(region: &str) -> Result<&'static str, TagError> {
    let unknown = || TagError::UnknownRegion(region.to_ascii_uppercase());
    if region.len() == 3 {
        let at = REGION_NUMBERS
            .binary_search_by(|(number, _)| number.cmp(&region))
            .map_err(|_| unknown())?;
        let (number, alpha_2) = REGION_NUMBERS[at];
        return Ok(if alpha_2.is_empty() { number } else { alpha_2 });
    }

    REGIONS
        .binary_search_by(|r| cmp_ignore_case(r, region))
        .map(|at| REGIONS[at])
        .map_err(|_| unknown())
}

/// Compares `a`, in any case, with the lowercase `b`
fn cmp_ignore_case(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What mkvmerge 100 writes for each tag: the LanguageBCP47 element and
    /// the Language element
    const WRITTEN: &[(&str, &str, &str)] = &[
        // plain codes
        ("en", "en", "eng"),
        ("EN", "en", "eng"),
        ("de", "de", "ger"),
        ("ja", "ja", "jpn"),
        ("und", "und", "und"),
        ("mul", "mul", "mul"),
        ("zxx", "zxx", "zxx"),
        ("mis", "mis", "mis"),
        ("fil", "fil", "fil"),
        ("haw", "haw", "haw"),
        ("gsw", "gsw", "gsw"),
        ("art", "art", "art"),
        ("sgn", "sgn", "sgn"),
        ("tlh", "tlh", "tlh"),
        ("afa", "afa", "afa"),
        ("sla", "sla", "sla"),
        ("bnt", "bnt", "bnt"),
        ("tw", "tw", "twi"),
        ("ak", "ak", "aka"),
        ("qaa", "qaa", "qaa"),
        ("qtz", "qtz", "qtz"),
        ("qua", "qua", "und"),
        // three-letter codes with a two-letter twin
        ("eng", "en", "eng"),
        ("ger", "de", "ger"),
        ("deu", "de", "ger"),
        ("fre", "fr", "fre"),
        ("fra", "fr", "fre"),
        ("chi", "zh", "chi"),
        ("zho", "zh", "chi"),
        ("nob", "nb", "nob"),
        ("nor", "no", "nor"),
        ("twi", "tw", "twi"),
        ("hbs", "sh", "und"),
        ("sh", "sh", "und"),
        // withdrawn and deprecated codes
        ("iw", "he", "heb"),
        ("mol", "ro", "rum"),
        ("scr", "hr", "hrv"),
        ("scc", "sr", "srp"),
        ("cqu", "quh", "und"),
        ("aam", "aas", "und"),
        ("drh", "khk", "und"),
        ("ajp", "apc", "ara"),
        // extended languages
        ("cmn", "cmn", "chi"),
        ("yue", "yue", "chi"),
        ("nan", "nan", "chi"),
        ("zh-yue", "yue", "chi"),
        ("zh-cmn-Hans", "cmn-Hans", "chi"),
        ("chi-yue", "yue", "chi"),
        ("zho-cmn-Hans", "cmn-Hans", "chi"),
        ("ar-arb", "arb", "ara"),
        ("ar-aao", "aao", "ara"),
        ("sgn-ase", "ase", "sgn"),
        ("sgn-ase-US", "ase-US", "sgn"),
        ("kok-knn", "knn", "kok"),
        ("lv-ltg", "ltg", "lav"),
        ("ms-zsm", "zsm", "may"),
        ("sw-swh", "swh", "swa"),
        ("uz-uzs", "uzs", "uzb"),
        ("ZH-YUE-hk", "yue-HK", "chi"),
        ("ase", "ase", "sgn"),
        ("knn", "knn", "kok"),
        ("ltg", "ltg", "lav"),
        // scripts
        ("en-Latn", "en-Latn", "eng"),
        ("sr-cyrl-rs", "sr-Cyrl-RS", "srp"),
        ("sr-LATN", "sr-Latn", "srp"),
        ("zh-hant-hk", "zh-Hant-HK", "chi"),
        ("zh-Hans", "zh-Hans", "chi"),
        ("cmn-Hans-CN", "cmn-Hans-CN", "chi"),
        ("nan-Hant-TW", "nan-Hant-TW", "chi"),
        ("qaa-Latn", "qaa-Latn", "qaa"),
        ("en-Qaaa", "en-Qaaa", "eng"),
        ("en-Qaai", "en-Qaai", "eng"),
        ("en-Zyyy", "en-Zyyy", "eng"),
        // regions
        ("en-us", "en-US", "eng"),
        ("en-GB", "en-GB", "eng"),
        ("en-XY", "en-XY", "eng"),
        ("en-AA", "en-AA", "eng"),
        ("en-ZZ", "en-ZZ", "eng"),
        ("en-QM", "en-QM", "eng"),
        ("en-EU", "en-EU", "eng"),
        ("es-XL", "es-XL", "spa"),
        ("de-DD", "de-DE", "ger"),
        ("my-BU", "my-MM", "bur"),
        ("de-DD-1901", "de-DE-1901", "ger"),
        // UN M.49 regions
        ("es-419", "es-419", "spa"),
        ("en-001", "en-001", "eng"),
        ("en-150", "en-150", "eng"),
        ("de-276", "de-DE", "ger"),
        // variants
        ("de-1901", "de-1901", "ger"),
        ("de-CH-1901", "de-CH-1901", "ger"),
        ("de-AT-1901-1996", "de-AT-1901-1996", "ger"),
        ("sl-rozaj", "sl-rozaj", "slv"),
        ("en-rozaj", "en-rozaj", "eng"),
        ("hy-arevela", "hy-arevela", "arm"),
        ("ja-Latn-hepburn-heploc", "ja-Latn-alalc97", "jpn"),
        ("Ja-latn-HEPBURN-heploc", "ja-Latn-alalc97", "jpn"),
        // extensions
        ("en-u-ca-gregory", "en-u-ca-gregory", "eng"),
        ("en-U-CA-GREGORY", "en-u-ca-gregory", "eng"),
        ("en-u-nu-latn-t-de", "en-t-de-u-nu-latn", "eng"),
        ("en-US-u-ca-gregory-t-de", "en-US-t-de-u-ca-gregory", "eng"),
        ("en-u-ca", "en-u-ca", "eng"),
        (
            "en-US-u-ca-gregory-x-abc",
            "en-US-u-ca-gregory-x-abc",
            "eng",
        ),
        // private use
        ("x-private", "x-private", "und"),
        ("en-x-foo", "en-x-foo", "eng"),
        ("en-US-x-Foo-BAR", "en-US-x-foo-bar", "eng"),
        ("und-x-foo", "und-x-foo", "und"),
        ("abc-x-y", "abc-x-y", "und"),
        ("en-001-x-a", "en-001-x-a", "eng"),
        // grandfathered and redundant tags
        ("i-klingon", "tlh", "tlh"),
        ("zh-min-nan", "nan", "chi"),
        ("en-GB-oed", "en-GB-oxendict", "eng"),
        ("art-lojban", "jbo", "jbo"),
        ("zh-guoyu", "cmn", "chi"),
        ("zh-hakka", "hak", "chi"),
        ("no-bok", "nb", "nob"),
        ("sgn-BE-FR", "sfb", "sgn"),
        ("i-ami", "ami", "und"),
        ("i-default", "i-default", "und"),
        ("I-Default", "i-default", "und"),
        ("i-enochian", "i-enochian", "und"),
        ("cel-gaulish", "cel-gaulish", "und"),
        ("zh-min", "zh-min", "und"),
        ("sgn-BR", "bzs", "sgn"),
        ("sgn-BR-x-foo", "bzs-x-foo", "sgn"),
        ("sgn-US", "ase", "sgn"),
        // the ISDCF's codes for local use
        ("qbp", "pt-BR", "por"),
        ("qms", "cmn-Hans", "chi"),
        ("qtm", "cmn-TW", "chi"),
        ("qms-Latn", "cmn-Hans", "chi"),
    ];

    /// Tags mkvmerge 100 refuses
    const REFUSED: &[&str] = &[
        // withdrawn and deprecated codes
        "in",
        "mo",
        "bh",
        // extended languages
        "en-yue",
        "zh-abc",
        "zh-yue-cmn",
        // scripts
        "en-Abcd",
        // regions
        "en-UK",
        // UN M.49 regions
        "de-830",
        "es-00419",
        "es-0419",
        // variants
        "de-1901-1901",
        "en-abcde",
        "en-US-posix",
        // extensions
        "en-a-bbb",
        "en-u-ca-gregory-u-nu-latn",
        "en-a",
        "en-u",
        "en-t-x-foo",
        // private use
        "x",
        "x-",
        "en-x",
        "en-x-abcdefghi",
        // unknown codes and malformed tags
        "xx",
        "xyz",
        "abcd",
        "abcdefgh",
        "en_US",
        "en-US-1",
        "Qaai",
        "e",
        "english",
        "fr_CA",
        "en-",
        "-en",
        "en--US",
        "zh-gan-hakka",
    ];

    /// Tags whose canonical form is no fixed point in mkvmerge
    const SIGN_LANGUAGES: &[&str] = &["sgn-DD", "SGN-dd", "sgn-FX", "sgn-Latn-DD", "sgn-FX-x-a"];

    #[test]
    fn tags_normalise_as_mkvmerge_writes_them() {
        for (tag, written, legacy) in WRITTEN {
            let parsed = LanguageTag::parse(tag).unwrap_or_else(|e| panic!("{tag}: {e}"));
            assert_eq!(parsed.to_string(), *written, "{tag}");
            assert_eq!(parsed.legacy_code(), *legacy, "{tag}");
        }
    }

    #[test]
    fn tags_mkvmerge_refuses() {
        for tag in REFUSED {
            assert!(LanguageTag::parse(tag).is_err(), "{tag}");
        }
    }

    #[test]
    fn the_canonical_form_is_a_fixed_point() {
        let tags = WRITTEN
            .iter()
            .map(|(tag, ..)| *tag)
            .chain(SIGN_LANGUAGES.iter().copied());
        for tag in tags {
            let once = LanguageTag::parse(tag).unwrap().to_string();
            let twice = LanguageTag::parse(&once).unwrap().to_string();
            assert_eq!(once, twice, "{tag}");
        }
    }

    #[test]
    fn where_mkvmerge_slips() {
        // mkvmerge takes the region number 0 as the first region without a
        // number, `AA`
        assert_eq!(
            LanguageTag::parse("de-000"),
            Err(TagError::UnknownRegion("000".to_owned()))
        );

        // mkvmerge looks for a grandfathered tag's preferred value in the
        // case given, so it writes `en-GB-oed` and `und`
        let oed = LanguageTag::parse("en-GB-OED").unwrap();
        assert_eq!(
            (oed.to_string().as_str(), oed.legacy_code()),
            ("en-GB-oxendict", "eng")
        );

        // mkvmerge compares an extended language's prefix with the start of
        // the primary subtag, so `ar` passes for `art`
        assert_eq!(
            LanguageTag::parse("art-arb-158"),
            Err(TagError::ExtlangAfterOtherLanguage {
                extlang: "arb".to_owned(),
                prefix: "ar",
            })
        );

        // mkvmerge replaces the region after the patterns, so it writes
        // `sgn-DE` and reads that back as `gsg`
        for (tag, canonical) in SIGN_LANGUAGES
            .iter()
            .zip(["gsg", "gsg", "fsl", "gsg-Latn", "fsl-x-a"])
        {
            assert_eq!(
                LanguageTag::parse(tag).unwrap().to_string(),
                canonical,
                "{tag}"
            );
        }
    }

    #[test]
    fn every_preferred_value_is_canonical() {
        let written = |s: &Subtags| {
            let mut tag = s.language.to_owned();
            for part in s.script.iter().chain(&s.region).chain(s.variants) {
                tag = format!("{tag}-{part}");
            }
            tag
        };
        for (pattern, replacement) in REPLACEMENTS {
            let pattern = written(pattern);
            assert!(LanguageTag::parse(&pattern).is_ok(), "{pattern}");
            let replacement = written(replacement);
            let parsed =
                LanguageTag::parse(&replacement).unwrap_or_else(|e| panic!("{replacement}: {e}"));
            assert_eq!(parsed.to_string(), replacement);
        }

        for (_, preferred) in GRANDFATHERED.iter().filter(|(_, p)| !p.is_empty()) {
            assert_eq!(
                LanguageTag::parse(preferred).unwrap().to_string(),
                *preferred
            );
        }
    }

    #[test]
    fn a_tag_gives_a_track_entry_its_two_codes() {
        use crate::matroska::Language;

        let entry = |tag: &str| Language::from(&LanguageTag::parse(tag).unwrap());
        let codes = |iso_639_2: &str, bcp47: &str| Language {
            iso_639_2: iso_639_2.to_owned(),
            bcp47: bcp47.to_owned(),
        };

        assert_eq!(entry("deu-AT"), codes("ger", "de-AT"));
        assert_eq!(entry("fre"), codes("fre", "fr"));
        // an extended language takes its macrolanguage's code
        assert_eq!(entry("yue"), codes("chi", "yue"));
    }
}
