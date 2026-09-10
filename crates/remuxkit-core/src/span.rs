use crate::probe::TrackKind;
use crate::spec::TrackRef;

/// A piece of a line with what it is
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub role: Role,
    pub part: Part,
}

/// What the text is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Text,
    /// A track class; `None` is the class of attachments and of tracks
    /// mkvmerge cannot select
    Kind(Option<TrackKind>),
    /// `#4`, with the track behind it for a frontend that shows its source
    Track(TrackRef),
    /// Secondary: sizes, titles, the index column
    Quiet,
    /// Codec names and file names
    Strong,
    Hdr,
    DolbyVision,
    Flags,
    Warn,
}

/// Where a span sits in a change line, for a layout that separates the
/// verb, the track it is about and the rest. Joiners are the sentence's
/// spaces and punctuation, which such a layout drops
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Verb,
    Subject,
    Detail,
    Joiner,
}

impl Span {
    pub fn new(role: Role, text: impl Into<String>) -> Span {
        Span {
            text: text.into(),
            role,
            part: Part::Detail,
        }
    }

    pub fn text(text: impl Into<String>) -> Span {
        Span::new(Role::Text, text)
    }

    pub fn joiner(text: impl Into<String>) -> Span {
        Span {
            text: text.into(),
            role: Role::Text,
            part: Part::Joiner,
        }
    }

    pub fn in_part(mut self, part: Part) -> Span {
        self.part = part;
        self
    }
}

/// The spans' text end to end
pub fn plain(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

/// Spans built in order, the whole line as one expression
#[derive(Debug, Default)]
pub struct Line(Vec<Span>);

impl Line {
    pub fn new() -> Line {
        Line::default()
    }

    pub fn push(mut self, span: Span) -> Line {
        self.0.push(span);
        self
    }

    pub fn span(self, role: Role, text: impl Into<String>) -> Line {
        self.push(Span::new(role, text))
    }

    pub fn text(self, text: impl Into<String>) -> Line {
        self.span(Role::Text, text)
    }

    pub fn quiet(self, text: impl Into<String>) -> Line {
        self.span(Role::Quiet, text)
    }

    pub fn joiner(self, text: &str) -> Line {
        self.push(Span::joiner(text))
    }

    pub fn verb(self, text: &str) -> Line {
        self.push(Span::text(text).in_part(Part::Verb))
    }

    /// `f` extends the line when there is a value
    pub fn maybe<T>(self, value: Option<T>, f: impl FnOnce(Line, T) -> Line) -> Line {
        match value {
            Some(v) => f(self, v),
            None => self,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn finish(self) -> Vec<Span> {
        self.0
    }
}
