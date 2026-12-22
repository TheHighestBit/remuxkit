//! The keys of the table of many files

use iced::Task;
use iced::advanced::widget::operate;

use super::{App, Message, Shown};
use crate::bulk::{self, BulkKey, OrderAnswer};
use crate::focus::{Area, Focus, Seen};
use crate::widgets::reveal;
use crate::widgets::stop::stops;
use crate::workbench;

impl App {
    /// Acts on a key of the table, which has the focus. One that edits sends
    /// what the button for it sends
    pub(super) fn on_key_of_many(&mut self, key: BulkKey) -> Task<Message> {
        if let BulkKey::Table(key) = key
            && key.moves_cursor()
        {
            self.bulk.move_cursor(&self.files, Some(key));
            return reveal(bulk::CURSOR);
        }

        let Some(message) = self.bulk.message_of(&self.files, key) else {
            return Task::none();
        };
        let opens_pane = matches!(
            message,
            bulk::Message::Processing(_) | bulk::Message::VideoProcessing
        );
        let task = self.handle(Message::Bulk(message));
        // a row that the edit took away leaves the cursor on the next one
        self.bulk.move_cursor(&self.files, None);
        let then = match () {
            _ if opens_pane => operate(stops()).map(Message::EnterProcessing),
            // the question stands under the last of the rows it is about
            _ if self.bulk.waits() => reveal(bulk::answer_stop(OrderAnswer::Cancel)),
            _ => reveal(bulk::CURSOR),
        };

        Task::batch([task, then])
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
