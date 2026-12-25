//! What is typed in the open rows, until the typing ends

use iced::widget::{Id, combo_box};
use remuxkit_core::bulk::RowKey;

use crate::workbench::languages::{Entry, entries, ranked};

/// The fields of the open rows. The user types in one of them at a time
#[derive(Debug)]
pub struct Fields {
    /// The tags that the selected files use. The picker offers them beside
    /// the list
    tags: Vec<String>,
    /// The search of the language boxes. Only one of them can be open
    pub languages: combo_box::State<Entry>,
    /// The row whose rarer flags show
    pub flags_open: Option<RowKey>,
    /// The row whose name is being typed, with its text once a key changed
    /// that. Every file is planned again once the typing ends, and not at
    /// each key
    typed: Option<(RowKey, Option<String>)>,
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
        self.typed = Some((row, None));
    }

    pub fn type_name(&mut self, row: RowKey, name: String) {
        self.typed = Some((row, Some(name)));
    }

    /// Ends the typing. `None` when no key changed the name
    pub fn take_typed(&mut self) -> Option<(RowKey, String)> {
        let (row, name) = self.typed.take()?;

        Some((row, name?))
    }

    /// Ends the typing without its name. The answer is whether a name was
    /// being typed
    pub fn drop_typed(&mut self) -> bool {
        self.typed.take().is_some()
    }

    /// What is typed as the name of `row`
    pub fn typed(&self, row: &RowKey) -> Option<&str> {
        let (typed, name) = self.typed.as_ref()?;

        name.as_deref().filter(|_| typed == row)
    }

    /// Whether `field` is the one that is being typed in
    pub fn types_in(&self, field: &Id) -> bool {
        (self.typed.as_ref()).is_some_and(|(row, _)| name_field(row) == *field)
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
