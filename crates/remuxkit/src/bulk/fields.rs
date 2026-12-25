//! What is typed in the open rows and as the title, until the typing ends

use iced::widget::{Id, combo_box};
use remuxkit_core::bulk::RowKey;

use crate::workbench::languages::{Entry, entries, ranked};

/// The field of the title of every file
pub const TITLE: Id = Id::new("bulk.title");

/// What a text is typed for
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// The name of the tracks on this row
    Name(RowKey),
    /// The title of every file
    Title,
}

impl Typed {
    /// The field that it is typed in
    fn field(&self) -> Id {
        match self {
            Typed::Name(row) => name_field(row),
            Typed::Title => TITLE,
        }
    }
}

/// The fields of the open rows and of the title. The user types in one of
/// them at a time
#[derive(Debug)]
pub struct Fields {
    /// The tags that the selected files use. The picker offers them beside
    /// the list
    tags: Vec<String>,
    /// The search of the language boxes. Only one of them can be open
    pub languages: combo_box::State<Entry>,
    /// The row whose rarer flags show
    pub flags_open: Option<RowKey>,
    /// The field being typed in, with its text once a key changed that.
    /// Every file is planned again once the typing ends, and not at each key
    typed: Option<(Typed, Option<String>)>,
}

impl Default for Fields {
    fn default() -> Fields {
        Fields {
            tags: Vec::new(),
            languages: combo_box::State::new(entries(&[])),
            flags_open: None,
            typed: None,
        }
    }
}

impl Fields {
    pub fn offer_tags(&mut self, tags: Vec<String>) {
        if tags != self.tags {
            self.tags = tags;
            self.reset_languages();
        }
    }

    pub fn reset_languages(&mut self) {
        self.languages = combo_box::State::new(entries(&self.tags));
    }

    /// Orders the list for what is typed, the best fits first
    pub fn rank_languages(&mut self, typed: &str) {
        let entries = ranked(&self.tags, typed);
        let typed = Entry::bare(typed);
        self.languages = combo_box::State::with_selection(entries, Some(&typed));
    }

    /// Shows the rarer flags of `row`, or hides them
    pub fn toggle_flags(&mut self, row: RowKey) {
        let open = self.flags_open.take();
        self.flags_open = (open.as_ref() != Some(&row)).then_some(row);
    }

    /// Makes the name of `row` a field. It holds the name that shows until
    /// a key changes that
    pub fn begin_name(&mut self, row: RowKey) {
        self.typed = Some((Typed::Name(row), None));
    }

    pub fn type_text(&mut self, of: Typed, text: String) {
        self.typed = Some((of, Some(text)));
    }

    /// Ends the typing. `None` when no key changed the text
    pub fn take_typed(&mut self) -> Option<(Typed, String)> {
        let (of, text) = self.typed.take()?;

        Some((of, text?))
    }

    /// Ends the typing without its text. The answer is whether it was of a
    /// name, whose field goes with it
    pub fn drop_typed(&mut self) -> bool {
        matches!(self.typed.take(), Some((Typed::Name(_), _)))
    }

    /// What is typed for `of`
    pub fn typed(&self, of: &Typed) -> Option<&str> {
        let (typed, text) = self.typed.as_ref()?;

        text.as_deref().filter(|_| typed == of)
    }

    /// Whether `field` is the one that is being typed in
    pub fn types_in(&self, field: &Id) -> bool {
        (self.typed.as_ref()).is_some_and(|(of, _)| of.field() == *field)
    }
}

/// The language box of `row`
pub fn language_field(row: &RowKey) -> Id {
    Id::from(format!("bulk.language_of.{row}"))
}

/// The field of the name of `row`
pub fn name_field(row: &RowKey) -> Id {
    Id::from(format!("bulk.name.{row}"))
}
