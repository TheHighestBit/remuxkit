use anstyle::{AnsiColor, Style};
use remuxkit_core::remux::TrackKind;
use remuxkit_core::span::{Role, Span};

pub(crate) const DIM: Style = Style::new().dimmed();
pub(crate) const BOLD: Style = Style::new().bold();
pub(crate) const KIND_VIDEO: Style = AnsiColor::Cyan.on_default().bold();
pub(crate) const KIND_AUDIO: Style = AnsiColor::Green.on_default().bold();
pub(crate) const KIND_SUBTITLE: Style = AnsiColor::Yellow.on_default().bold();
pub(crate) const KIND_OTHER: Style = AnsiColor::Blue.on_default().bold();
pub(crate) const DV: Style = AnsiColor::Magenta.on_default();
pub(crate) const HDR: Style = AnsiColor::Cyan.on_default();
pub(crate) const FLAGS: Style = AnsiColor::Yellow.on_default();
pub(crate) const WARN: Style = AnsiColor::Red.on_default().bold();

/// Whether to emit ANSI styling
#[derive(Clone, Copy)]
pub(crate) struct Theme {
    pub(crate) enabled: bool,
}

impl Theme {
    pub(crate) fn detect() -> Self {
        Theme {
            enabled: !matches!(
                anstream::AutoStream::choice(&std::io::stdout()),
                anstream::ColorChoice::Never
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn plain() -> Self {
        Theme { enabled: false }
    }

    pub(crate) fn paint(&self, style: Style, s: impl Into<String>) -> String {
        let s = s.into();
        if self.enabled {
            format!("{style}{s}{style:#}")
        } else {
            s
        }
    }

    /// The spans' text, each in its role's style
    pub(crate) fn render(&self, spans: &[Span]) -> String {
        spans
            .iter()
            .map(|s| match style(s.role) {
                Some(st) => self.paint(st, s.text.clone()),
                None => s.text.clone(),
            })
            .collect()
    }
}

/// The palette's style for a role; `None` reads as the text around it
fn style(role: Role) -> Option<Style> {
    Some(match role {
        Role::Text | Role::Track(_) => return None,
        Role::Kind(Some(TrackKind::Video)) => KIND_VIDEO,
        Role::Kind(Some(TrackKind::Audio)) => KIND_AUDIO,
        Role::Kind(Some(TrackKind::Subtitle)) => KIND_SUBTITLE,
        Role::Kind(None) => KIND_OTHER,
        Role::Quiet => DIM,
        Role::Strong => BOLD,
        Role::Hdr => HDR,
        Role::DolbyVision => DV,
        Role::Flags => FLAGS,
        Role::Warn => WARN,
    })
}
