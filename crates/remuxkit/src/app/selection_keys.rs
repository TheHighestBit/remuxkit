//! The keys of the table of many files

use iced::Task;

use super::{App, Message, Shown};
use crate::bulk;
use crate::focus::{Area, Focus, Seen};
use crate::widgets::reveal;
use crate::workbench::{self, TableKey};

impl App {
    /// Acts on a key of the table, which has the focus
    pub(super) fn on_key_of_many(&mut self, key: TableKey) -> Task<Message> {
        if !key.moves_cursor() {
            return Task::none();
        }

        self.bulk.move_cursor(&self.files, Some(key));

        reveal(bulk::CURSOR)
    }

    /// Puts the cursor of the table on a row, and scrolls it into view
    pub(super) fn place_cursor(&mut self) -> Task<Message> {
        if self.shown != Shown::Selection {
            return self.handle(Message::Workbench(workbench::Message::PlaceCursor));
        }

        self.bulk.move_cursor(&self.files, None);

        reveal(bulk::CURSOR)
    }

    /// Moves the cursor to the row whose control `message` came from, before
    /// the message is handled. After a press of the pointer the keys act
    /// there at once, unless the press put the focus on that control. A
    /// control of the pane beside the table moves no cursor
    pub(super) fn point_cursor(&mut self, message: &bulk::Message) {
        let pressed = self.focus.seen == Seen::Hidden;
        let by_key = self.focus.on_table() && !pressed;
        if self.shown != Shown::Selection || self.focus.area != Area::Workbench || by_key {
            return;
        }

        if self.bulk.point_cursor(&self.files, message) && pressed {
            self.focus = Focus::table(Seen::Placed);
        }
    }
}
