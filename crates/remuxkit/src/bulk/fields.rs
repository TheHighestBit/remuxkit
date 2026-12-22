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
    /// The name being typed, and its row. Every file is planned again once
    /// the typing ends, and not at each key
    name: Option<(RowKey, String)>,
}

impl Default for Fields {
    fn default() -> Fields {
        Fields {
            tags: Vec::new(),
            languages: combo_box::State::new(entries(&[])),
            name: None,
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

    pub fn type_name(&mut self, row: RowKey, name: String) {
        self.name = Some((row, name));
    }

    pub fn take_name(&mut self) -> Option<(RowKey, String)> {
        self.name.take()
    }

    /// What is typed as the name of `row`
    pub fn name_of(&self, row: &RowKey) -> Option<&str> {
        let typed = self.name.as_ref().filter(|(of, _)| of == row);

        typed.map(|(_, name)| name.as_str())
    }

    /// Whether `field` is the one a name is being typed in
    pub fn types_in(&self, field: &Id) -> bool {
        let typed = self.name.as_ref();

        typed.is_some_and(|(row, _)| name_field(row) == *field)
    }
}

/// The field of the name of `row`
pub fn name_field(row: &RowKey) -> Id {
    Id::from(format!("bulk.name.{row}"))
}
