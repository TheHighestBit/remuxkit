//! The sync of a row's tracks. Its shift and its stretch are set on their
//! own, so that files which differ in the one keep it when the other is set

use remuxkit_core::spec::{Rational, TrackSync};

use crate::workbench::SyncField;

/// What is set of a sync, and what is left as each track has it
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncEdit {
    /// Switched on or off
    pub on: Option<bool>,
    pub shift_ms: Option<i64>,
    /// `Some(None)` for no stretch
    pub stretch: Option<Option<Rational>>,
}

impl SyncEdit {
    pub fn switched(on: bool) -> SyncEdit {
        SyncEdit {
            on: Some(on),
            ..SyncEdit::default()
        }
    }

    /// What `typed` sets in `field`. `None` while it is no value yet
    pub fn typed(field: SyncField, typed: &str) -> Option<SyncEdit> {
        let set = field.apply(TrackSync::default(), typed)?;

        Some(match field {
            SyncField::Shift => SyncEdit {
                shift_ms: Some(set.shift_ms),
                ..SyncEdit::default()
            },
            SyncField::Stretch => SyncEdit {
                stretch: Some(set.stretch),
                ..SyncEdit::default()
            },
        })
    }

    /// The edit that makes a track's sync `sync`
    pub fn of(sync: Option<TrackSync>) -> SyncEdit {
        SyncEdit {
            on: Some(sync.is_some()),
            shift_ms: sync.map(|sync| sync.shift_ms),
            stretch: sync.map(|sync| sync.stretch),
        }
    }

    /// The sync of a track that has `now`, after the edit
    pub fn made(self, now: Option<TrackSync>) -> Option<TrackSync> {
        let now = match self.on {
            Some(true) => now.unwrap_or_default(),
            Some(false) => return None,
            None => now?,
        };

        Some(TrackSync {
            shift_ms: self.shift_ms.unwrap_or(now.shift_ms),
            stretch: self.stretch.unwrap_or(now.stretch),
        })
    }

    /// `earlier` and then this one
    pub fn after(self, earlier: SyncEdit) -> SyncEdit {
        match self.on {
            Some(_) => self,
            None => SyncEdit {
                on: earlier.on,
                shift_ms: self.shift_ms.or(earlier.shift_ms),
                stretch: self.stretch.or(earlier.stretch),
            },
        }
    }

    /// The shift and the stretch that are set, as in `+250 ms`. `None` while
    /// neither moves anything
    pub fn words(self) -> Option<String> {
        let sync = TrackSync {
            shift_ms: self.shift_ms.unwrap_or_default(),
            stretch: self.stretch.flatten(),
        };

        (sync != TrackSync::default()).then(|| sync.to_string())
    }
}
