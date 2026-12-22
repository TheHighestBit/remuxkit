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
    /// The text being typed. Every file is planned again once the typing
    /// ends, and not at each key
    typed: Option<(Typed, String)>,
}

impl Default for Fields {
    fn default() -> Fields {
        Fields {
            tags: Vec::new(),
            languages: combo_box::State::new(entries(&[])),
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

    pub fn type_text(&mut self, of: Typed, text: String) {
        self.typed = Some((of, text));
    }

    pub fn take_typed(&mut self) -> Option<(Typed, String)> {
        self.typed.take()
    }

    /// What is typed as the name of `row`
    pub fn name_of(&self, row: &RowKey) -> Option<&str> {
        match &self.typed {
            Some((Typed::Name(of), name)) if of == row => Some(name),
            _ => None,
        }
    }

    /// What is typed as the title
    pub fn title(&self) -> Option<&str> {
        match &self.typed {
            Some((Typed::Title, title)) => Some(title),
            _ => None,
        }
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
