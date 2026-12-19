use super::table::{OptionOf, ParameterTable, ValueKind};
use crate::spec::{EncoderParameters, Parameter, VideoCodec, VideoEncoder};

/// Why a line of parameters does not read
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LineProblem {
    #[error("a quote is never closed")]
    OpenQuote,
    #[error("\"{0}\" needs a value after it")]
    NoValue(String),
    #[error("\"{0}\" is an option of another stream than the video")]
    OtherStream(String),
    #[error("\"{0}\" names no parameter")]
    NoName(String),
    /// Between two `/` of a stream's recorded settings
    #[error("\"{0}\" is more than one setting between two \"/\"")]
    SeveralSettings(String),
}

/// A line of parameters that does not read
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{problem}")]
pub struct LineError {
    /// The byte of the text where the part that does not read starts
    pub at: usize,
    pub problem: LineProblem,
}

/// The form an encoder's line is written in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineForm {
    /// The options of x265's own program: `--crf 18 --no-sao`. A switch
    /// takes no value
    X265,
    /// The options of SVT-AV1's own program: `--crf 30 --enable-qm 1`.
    /// Every option takes a value
    SvtAv1,
    /// ffmpeg's options: `-rc vbr -cq 22`
    Ffmpeg,
}

fn line_form(table: &ParameterTable) -> LineForm {
    match (table.encoder, table.codec) {
        (VideoEncoder::Cpu, VideoCodec::Hevc) => LineForm::X265,
        (VideoEncoder::Cpu, VideoCodec::Av1) => LineForm::SvtAv1,
        _ => LineForm::Ffmpeg,
    }
}

/// The ffmpeg options whose value holds a library's own parameters
const LIBRARY_OPTIONS: [&str; 2] = ["x265-params", "svtav1-params"];

#[derive(Debug)]
struct Token {
    text: String,
    at: usize,
    /// Whether quotes held a part of it
    quoted: bool,
}

impl Token {
    /// Whether the part is the `/` that stands between two of the
    /// settings x265 records
    fn is_bar(&self) -> bool {
        self.text == "/" && !self.quoted
    }
}

/// The parts of `text` between its spaces and line breaks. A part in
/// single or double quotes is kept whole, and the quotes are dropped. A
/// backslash is kept, since ffmpeg reads it inside a library's option
fn tokens(text: &str) -> Result<Vec<Token>, LineError> {
    let mut tokens = Vec::new();
    let mut current: Option<Token> = None;
    let mut quote: Option<(char, usize)> = None;
    for (at, c) in text.char_indices() {
        match quote {
            Some((open, _)) if c == open => quote = None,
            Some(_) => current.as_mut().unwrap().text.push(c),
            None if c.is_whitespace() => tokens.extend(current.take()),
            None => {
                let token = current.get_or_insert_with(|| Token {
                    text: String::new(),
                    at,
                    quoted: false,
                });
                match c {
                    '\'' | '"' => {
                        quote = Some((c, at));
                        token.quoted = true;
                    }
                    _ => token.text.push(c),
                }
            }
        }
    }
    if let Some((_, at)) = quote {
        let problem = LineProblem::OpenQuote;
        return Err(LineError { at, problem });
    }

    tokens.extend(current);

    Ok(tokens)
}

/// The parts of a library's parameter string, as ffmpeg splits the value
/// of `-x265-params`: at each `:` that no backslash escapes and no single
/// quotes hold. A part's name ends at its first such `=`. A part without
/// one has no value
fn library_parts(text: &str) -> Vec<(String, Option<String>)> {
    let mut parts = Vec::new();
    let (mut name, mut value) = (String::new(), None::<String>);
    let (mut escaped, mut quoted) = (false, false);
    for c in text.chars() {
        let literal = escaped || (quoted && c != '\'');
        escaped = false;
        match c {
            _ if literal => value.as_mut().unwrap_or(&mut name).push(c),
            '\\' => escaped = true,
            '\'' => quoted = !quoted,
            ':' => parts.push((std::mem::take(&mut name), value.take())),
            '=' if value.is_none() => value = Some(String::new()),
            _ => value.as_mut().unwrap_or(&mut name).push(c),
        }
    }
    parts.push((name, value));
    parts.retain(|(name, value)| !name.is_empty() || value.is_some());

    parts
}

fn is_switch(table: &ParameterTable, name: &str) -> Option<bool> {
    let entry = table.entry(name)?;

    Some(matches!(entry.kind, Some(ValueKind::Switch)))
}

/// The parameter that the name `no-NAME` turns off. `None` when the table
/// holds `name` itself. `None` too when it holds `NAME` as something
/// other than a switch, without a value that turns it off
fn turned_off<'a>(table: &ParameterTable, name: &'a str) -> Option<&'a str> {
    let positive = name.strip_prefix("no-")?;
    if table.entry(name).is_some() {
        return None;
    }

    let turns_off = match table.entry(positive) {
        Some(entry) => matches!(entry.kind, Some(ValueKind::Switch)) || entry.off.is_some(),
        None => true,
    };

    turns_off.then_some(positive)
}

/// The parameter of a `name` with a value or without one, as a library
/// reads it. A bare name turns a switch on. `no-NAME` turns `NAME` off,
/// and with a value it turns a switch to the opposite of the value. A
/// parameter that is no switch is turned off by the value its entry
/// gives. A `no-NAME=0` names no value for one, and is left as written
fn library_parameter(table: &ParameterTable, name: &str, value: Option<&str>) -> Parameter {
    let as_written = || Parameter::new(name, value.unwrap_or("1"));
    let Some(positive) = turned_off(table, name) else {
        return as_written();
    };

    let on = ["0", "false", "no"].contains(&value.unwrap_or("1"));
    let off = (table.entry(positive)).and_then(|entry| entry.off.as_deref());

    match (off, on) {
        (Some(off), false) => Parameter::new(positive, off),
        (Some(_), true) => as_written(),
        (None, _) => Parameter::new(positive, if on { "1" } else { "0" }),
    }
}

/// Reads `text` as the parameters of a line for the encoder of `table`.
/// It takes the options of the encoder's own program, ffmpeg's options, a
/// library's parameter string and the settings x265 records in a stream.
/// It reads every name as written. Whether the table has a name, and
/// takes its value, is for [`super::parameter_problems`]
pub fn read_line(table: &ParameterTable, text: &str) -> Result<EncoderParameters, LineError> {
    let tokens = tokens(text)?;
    if tokens.iter().any(Token::is_bar) {
        return recorded_settings(table, &tokens);
    }

    let form = line_form(table);
    let mut parameters = Vec::new();
    let mut rest = tokens.iter().peekable();
    while let Some(token) = rest.next() {
        let needs_value = |name: &str| LineError {
            at: token.at,
            problem: LineProblem::NoValue(name.to_owned()),
        };
        let unnamed = || LineError {
            at: token.at,
            problem: LineProblem::NoName(token.text.clone()),
        };

        if let Some(option) = token.text.strip_prefix("--") {
            if let Some((name, value)) = option.split_once('=') {
                let name = Some(name).filter(|name| !name.is_empty());
                parameters.push(Parameter::new(name.ok_or_else(unnamed)?, value));
                continue;
            }

            if option.is_empty() {
                return Err(unnamed());
            }

            let next_is_option = rest.peek().is_none_or(|next| next.text.starts_with("--"));
            let bare = match (form, is_switch(table, option)) {
                (LineForm::X265, Some(switch)) => switch,
                (LineForm::X265, None) => turned_off(table, option).is_some() || next_is_option,
                (LineForm::SvtAv1 | LineForm::Ffmpeg, _) => false,
            };
            if bare {
                parameters.push(library_parameter(table, option, None));
            } else {
                let value = rest.next().ok_or_else(|| needs_value(option))?;
                parameters.push(Parameter::new(option, value.text.as_str()));
            }
        } else if let Some(option) = token.text.strip_prefix('-') {
            let name = match option.split_once(':') {
                Some((name, "v" | "v:0")) => name,
                Some(_) => {
                    let problem = LineProblem::OtherStream(token.text.clone());
                    return Err(LineError {
                        at: token.at,
                        problem,
                    });
                }
                None => option,
            };
            if name.is_empty() {
                return Err(unnamed());
            }

            let value = rest.next().ok_or_else(|| needs_value(name))?;
            if LIBRARY_OPTIONS.contains(&name) {
                parameters.extend(library_string(table, value)?);
            } else {
                parameters.push(Parameter::new(name, value.text.as_str()));
            }
        } else {
            parameters.extend(library_string(table, token)?);
        }
    }

    Ok(EncoderParameters::new(parameters))
}

fn library_string(table: &ParameterTable, token: &Token) -> Result<Vec<Parameter>, LineError> {
    let parts = library_parts(&token.text);
    let read = |(name, value): &(String, Option<String>)| {
        if name.is_empty() {
            let problem = LineProblem::NoName(token.text.clone());
            return Err(LineError {
                at: token.at,
                problem,
            });
        }

        Ok(library_parameter(table, name, value.as_deref()))
    };

    parts.iter().map(read).collect()
}

/// The settings x265 records in a stream, as a reader of the file shows
/// them: `crf=18.0 / no-sao / aq-mode=3`. Each setting stands between two
/// `/`, and a colon is part of its value
fn recorded_settings(
    table: &ParameterTable,
    tokens: &[Token],
) -> Result<EncoderParameters, LineError> {
    let mut parameters = Vec::new();
    for setting in tokens.split(Token::is_bar) {
        let [token] = setting else {
            let Some(first) = setting.first() else {
                continue;
            };

            let texts: Vec<&str> = setting.iter().map(|token| token.text.as_str()).collect();
            let problem = LineProblem::SeveralSettings(texts.join(" "));
            return Err(LineError {
                at: first.at,
                problem,
            });
        };
        let (name, value) = match token.text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (token.text.as_str(), None),
        };
        if name.is_empty() {
            let problem = LineProblem::NoName(token.text.clone());
            return Err(LineError {
                at: token.at,
                problem,
            });
        }

        parameters.push(library_parameter(table, name, value));
    }

    Ok(EncoderParameters::new(parameters))
}

/// Whether `text` is a line of the settings x265 records in a stream, with
/// a `/` between two settings. Such a line reads no option of a program
/// after a setting
pub fn is_line_of_recorded_settings(text: &str) -> bool {
    tokens(text).is_ok_and(|tokens| tokens.iter().any(Token::is_bar))
}

/// `text` as one part of a line. Text with a space, a quote or nothing in
/// it is put in quotes, in single ones but for a single quote itself. So
/// is a lone `/`, which a line of recorded settings has between two
fn quoted(text: &str) -> String {
    let plain = !text.is_empty()
        && text != "/"
        && !text.contains(|c: char| c.is_whitespace() || "'\"".contains(c));
    if plain {
        return text.to_owned();
    }

    let runs: Vec<String> = text.split('\'').map(|run| format!("'{run}'")).collect();

    runs.join("\"'\"")
}

/// `parameters` as a line of the encoder of `table`, which [`read_line`]
/// reads back into the same parameters. x265 and SVT-AV1 get the options
/// of their own programs, and a GPU encoder ffmpeg's. An option that
/// ffmpeg has for every encoder, or for itself, is written as ffmpeg's in
/// every line: x265's program has no `--g`
pub fn write_line(table: &ParameterTable, parameters: &EncoderParameters) -> String {
    let form = line_form(table);
    let written = parameters.iter().map(|parameter| {
        let (name, value) = (quoted(&parameter.name), quoted(&parameter.value));
        let of_ffmpeg_alone = is_ffmpegs_alone(table, &parameter.name);
        match form {
            _ if of_ffmpeg_alone => format!("-{name} {value}"),
            LineForm::Ffmpeg => format!("-{name} {value}"),
            LineForm::SvtAv1 => format!("--{name} {value}"),
            LineForm::X265 if is_switch(table, &parameter.name) == Some(true) => {
                match parameter.value.as_str() {
                    "1" => format!("--{name}"),
                    "0" => format!("--no-{name}"),
                    _ => format!("--{name}={value}"),
                }
            }
            LineForm::X265 => format!("--{name} {value}"),
        }
    });

    written.collect::<Vec<_>>().join(" ")
}

/// Whether `name` is an option that ffmpeg has for every encoder, or for
/// itself. Every line gives such an option as ffmpeg's
fn is_ffmpegs_alone(table: &ParameterTable, name: &str) -> bool {
    let entry = table.entry(name);

    entry.is_some_and(|entry| entry.option_of != OptionOf::Encoder)
}

/// The parameter `name` as a line of the encoder of `table` names it,
/// ahead of its value: `--crf` in a line of x265 or SVT-AV1, `-rc` in a
/// GPU encoder's
pub fn write_name(table: &ParameterTable, name: &str) -> String {
    let of_ffmpeg_alone = is_ffmpegs_alone(table, name);
    let name = quoted(name);
    match line_form(table) {
        LineForm::X265 | LineForm::SvtAv1 if !of_ffmpeg_alone => format!("--{name}"),
        _ => format!("-{name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(codec: &str, encoder: &str) -> ParameterTable {
        let json = format!(
            r#"{{
            "codec": "{codec}",
            "encoder": "{encoder}",
            "library": "made-up",
            "version": "1",
            "parameters": [
                {{"name": "strength", "reaches": "library", "state": "open",
                  "type": {{"kind": "whole"}}}},
                {{"name": "edges", "reaches": "library", "state": "open",
                  "type": {{"kind": "text"}}}},
                {{"name": "smooth", "reaches": "library", "state": "open",
                  "type": {{"kind": "switch"}}}},
                {{"name": "no-grain", "reaches": "library", "state": "open",
                  "type": {{"kind": "switch"}}}},
                {{"name": "cut", "reaches": "library", "state": "open",
                  "type": {{"kind": "text"}}, "off": "none"}},
                {{"name": "speed", "reaches": "ffmpeg", "state": "open",
                  "type": {{"kind": "text"}}}},
                {{"name": "gap", "reaches": "ffmpeg", "option_of": "every_encoder",
                  "state": "open", "type": {{"kind": "whole"}}}}
            ]
        }}"#
        );

        serde_json::from_str(&json).unwrap()
    }

    fn x265() -> ParameterTable {
        table("hevc", "cpu")
    }

    fn svt_av1() -> ParameterTable {
        table("av1", "cpu")
    }

    fn gpu() -> ParameterTable {
        table("hevc", "nvenc")
    }

    fn list(pairs: &[(&str, &str)]) -> EncoderParameters {
        let parameters = (pairs.iter()).map(|(name, value)| Parameter::new(*name, *value));

        EncoderParameters::new(parameters.collect())
    }

    fn read(table: &ParameterTable, text: &str) -> EncoderParameters {
        read_line(table, text).unwrap_or_else(|error| panic!("{text}: {error:?}"))
    }

    fn problem(table: &ParameterTable, text: &str) -> (usize, LineProblem) {
        let error = read_line(table, text).unwrap_err();

        (error.at, error.problem)
    }

    #[test]
    fn x265s_own_options_give_a_switch_no_value_and_any_other_the_next_part() {
        let text = "--speed slow --strength 18 --smooth --no-smooth --edges -3:-3 --strength=4";
        let read_as = [
            ("speed", "slow"),
            ("strength", "18"),
            ("smooth", "1"),
            ("smooth", "0"),
            ("edges", "-3:-3"),
            ("strength", "4"),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));
    }

    /// The table has no kind for a name it lacks. Such a name takes the
    /// next part as its value, unless that part is an option or the name
    /// turns a switch off
    #[test]
    fn a_name_the_table_lacks_takes_the_part_after_it_unless_that_is_an_option() {
        let text = "--tone 3 --sharp --bias -2 --no-haze --last";
        let read_as = [
            ("tone", "3"),
            ("sharp", "1"),
            ("bias", "-2"),
            ("haze", "0"),
            ("last", "1"),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));
    }

    #[test]
    fn a_name_that_starts_with_no_is_its_own_where_the_table_holds_it() {
        let read_as = [("no-grain", "1"), ("no-strength", "1"), ("no-edges", "x")];
        let text = "--no-grain --no-strength --no-edges x";
        assert_eq!(read(&x265(), text), list(&read_as));
    }

    #[test]
    fn svt_av1s_own_options_each_take_the_next_part_a_switch_too() {
        let text = "--speed 8 --smooth 1 --no-smooth 0 --edges -1";
        let read_as = [
            ("speed", "8"),
            ("smooth", "1"),
            ("no-smooth", "0"),
            ("edges", "-1"),
        ];
        assert_eq!(read(&svt_av1(), text), list(&read_as));
        assert_eq!(
            problem(&svt_av1(), "--speed 8 --smooth"),
            (10, LineProblem::NoValue("smooth".to_owned()))
        );
    }

    #[test]
    fn an_ffmpeg_option_takes_the_next_part_and_loses_the_videos_stream_specifier() {
        let text = "-speed p7 -strength:v 22 -smooth:v:0 1 -edges -1";
        let read_as = [
            ("speed", "p7"),
            ("strength", "22"),
            ("smooth", "1"),
            ("edges", "-1"),
        ];
        for table in [gpu(), x265(), svt_av1()] {
            assert_eq!(read(&table, text), list(&read_as));
        }

        assert_eq!(
            problem(&gpu(), "-speed p7 -strength:a 2"),
            (10, LineProblem::OtherStream("-strength:a".to_owned()))
        );
        assert_eq!(
            problem(&gpu(), "-speed p7 -strength:v:1 2"),
            (10, LineProblem::OtherStream("-strength:v:1".to_owned()))
        );
        assert_eq!(
            problem(&gpu(), "-speed"),
            (0, LineProblem::NoValue("speed".to_owned()))
        );
    }

    #[test]
    fn a_library_string_is_split_at_its_colons_bare_or_as_the_value_of_its_ffmpeg_option() {
        let read_as = [
            ("strength", "18"),
            ("smooth", "0"),
            ("edges", "3"),
            ("smooth", "1"),
        ];
        let bare = "strength=18:no-smooth=1:edges=3:smooth";
        assert_eq!(read(&x265(), bare), list(&read_as));
        let in_option = format!("-x265-params {bare}");
        assert_eq!(read(&x265(), &in_option), list(&read_as));
        let in_quotes = format!("-svtav1-params \"{bare}\"");
        assert_eq!(read(&svt_av1(), &in_quotes), list(&read_as));

        let mixed = "-speed slow -x265-params strength=18 --smooth edges=3";
        let read_as = [
            ("speed", "slow"),
            ("strength", "18"),
            ("smooth", "1"),
            ("edges", "3"),
        ];
        assert_eq!(read(&x265(), mixed), list(&read_as));
    }

    #[test]
    fn a_library_string_keeps_what_a_backslash_escapes_or_single_quotes_hold() {
        let text = r#"edges=-1\:-1:strength=2 "edges='a:b=c'" edges=a=b edges=a\\b edges="#;
        let read_as = [
            ("edges", "-1:-1"),
            ("strength", "2"),
            ("edges", "a:b=c"),
            ("edges", "a=b"),
            ("edges", "a\\b"),
            ("edges", ""),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));
    }

    #[test]
    fn no_before_a_switch_turns_it_to_the_opposite_of_its_value() {
        let text = "no-smooth=1:no-smooth=0:no-smooth=true:no-smooth=false:no-smooth";
        let read_as = [
            ("smooth", "0"),
            ("smooth", "1"),
            ("smooth", "0"),
            ("smooth", "1"),
            ("smooth", "0"),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));
    }

    /// x265's program has `--no-scenecut`, whose parameter is a number
    #[test]
    fn no_before_a_parameter_that_is_no_switch_gives_it_the_value_that_turns_it_off() {
        let text = "--no-cut -speed slow no-cut=1 no-cut=0 --no-cut --smooth";
        let read_as = [
            ("cut", "none"),
            ("speed", "slow"),
            ("cut", "none"),
            ("no-cut", "0"),
            ("cut", "none"),
            ("smooth", "1"),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));

        let recorded = "strength=18 / no-cut / cut=3";
        let read_as = [("strength", "18"), ("cut", "none"), ("cut", "3")];
        assert_eq!(read(&x265(), recorded), list(&read_as));
    }

    #[test]
    fn a_streams_recorded_settings_stand_between_slashes_and_keep_their_colons() {
        let text = "strength=18.0 / no-smooth / edges=-1:-1 /\n smooth / tone=3 / no-haze";
        let read_as = [
            ("strength", "18.0"),
            ("smooth", "0"),
            ("edges", "-1:-1"),
            ("smooth", "1"),
            ("tone", "3"),
            ("haze", "0"),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));
        assert_eq!(
            problem(&x265(), "strength=18 / smooth edges=2 / tone=3"),
            (
                14,
                LineProblem::SeveralSettings("smooth edges=2".to_owned())
            )
        );
    }

    #[test]
    fn a_line_with_a_slash_between_two_parts_is_one_of_recorded_settings() {
        assert!(is_line_of_recorded_settings("strength=18 / no-smooth"));
        assert!(is_line_of_recorded_settings("strength=18 /"));

        assert!(!is_line_of_recorded_settings("--strength 18 --no-smooth"));
        assert!(!is_line_of_recorded_settings(""));
        // a slash inside a part, or in quotes, is a value
        assert!(!is_line_of_recorded_settings("--edges a/b --speed '/'"));
        assert!(!is_line_of_recorded_settings("--edges 'a / b"), "no line");
    }

    #[test]
    fn a_part_in_quotes_is_one_part_and_a_line_break_parts_like_a_space() {
        let text = "--edges 'a b'\n--speed \"c  d\"\t--edges a\"b c\"'d e' --edges ''";
        let read_as = [
            ("edges", "a b"),
            ("speed", "c  d"),
            ("edges", "ab cd e"),
            ("edges", ""),
        ];
        assert_eq!(read(&x265(), text), list(&read_as));
        assert_eq!(read(&x265(), "  \n "), list(&[]));
        assert_eq!(
            problem(&x265(), "--edges 'a b"),
            (8, LineProblem::OpenQuote)
        );
    }

    #[test]
    fn a_part_without_a_name_does_not_read() {
        let unnamed = |text: &str| LineProblem::NoName(text.to_owned());
        assert_eq!(problem(&x265(), "--speed slow --"), (13, unnamed("--")));
        assert_eq!(problem(&x265(), "--=3"), (0, unnamed("--=3")));
        assert_eq!(problem(&gpu(), "- 3"), (0, unnamed("-")));
        assert_eq!(
            problem(&x265(), "strength=1:=3"),
            (0, unnamed("strength=1:=3"))
        );
        assert_eq!(problem(&x265(), "a=1 / =3"), (6, unnamed("=3")));
    }

    #[test]
    fn a_line_is_written_in_the_form_of_its_encoder() {
        let parameters = list(&[
            ("speed", "slow"),
            ("strength", "18"),
            ("smooth", "1"),
            ("smooth", "0"),
            ("smooth", "true"),
            ("edges", "-1:-1"),
            ("tone", "1"),
        ]);
        assert_eq!(
            write_line(&x265(), &parameters),
            "--speed slow --strength 18 --smooth --no-smooth --smooth=true --edges -1:-1 --tone 1"
        );
        assert_eq!(
            write_line(&svt_av1(), &parameters),
            "--speed slow --strength 18 --smooth 1 --smooth 0 --smooth true --edges -1:-1 --tone 1"
        );
        assert_eq!(
            write_line(&gpu(), &parameters),
            "-speed slow -strength 18 -smooth 1 -smooth 0 -smooth true -edges -1:-1 -tone 1"
        );
    }

    #[test]
    fn a_parameter_is_named_in_the_form_of_its_encoder() {
        assert_eq!(write_name(&x265(), "strength"), "--strength");
        assert_eq!(write_name(&svt_av1(), "strength"), "--strength");
        assert_eq!(write_name(&gpu(), "strength"), "-strength");
        // ffmpeg has it for every encoder
        assert_eq!(write_name(&x265(), "gap"), "-gap");
        assert_eq!(write_name(&svt_av1(), "gap"), "-gap");
    }

    #[test]
    fn an_option_ffmpeg_has_for_every_encoder_is_written_as_ffmpegs_in_every_form() {
        let parameters = list(&[("strength", "18"), ("gap", "240"), ("smooth", "1")]);
        assert_eq!(
            write_line(&x265(), &parameters),
            "--strength 18 -gap 240 --smooth"
        );
        assert_eq!(
            write_line(&svt_av1(), &parameters),
            "--strength 18 -gap 240 --smooth 1"
        );
        assert_eq!(
            write_line(&gpu(), &parameters),
            "-strength 18 -gap 240 -smooth 1"
        );
    }

    #[test]
    fn a_written_line_reads_back_into_the_same_parameters() {
        let parameters = list(&[
            ("speed", "slow"),
            ("smooth", "1"),
            ("smooth", "0"),
            ("smooth", "auto"),
            ("no-grain", "1"),
            ("no-grain", "0"),
            ("edges", "a b"),
            ("edges", ""),
            ("edges", "it's \"so\""),
            ("edges", "-3:-3"),
            ("edges", "a=b"),
            ("edges", "/"),
            ("cut", "none"),
            ("tone", "0"),
            ("haze", "x\ty"),
            ("gap", "240"),
            ("gap", "-1"),
        ]);
        for table in [x265(), svt_av1(), gpu()] {
            let line = write_line(&table, &parameters);
            assert_eq!(read(&table, &line), parameters, "{line}");
        }
    }
}
