//! The keys of the table of many files

use iced::Task;
use iced::advanced::widget::operate;
use iced::widget::{Id, operation};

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

        if let BulkKey::Table(key) = key
            && let Some(field) = self.bulk.field_of(&self.files, key)
        {
            return self.enter_field(field);
        }

        let Some(message) = self.bulk.message_of(&self.files, key) else {
            return Task::none();
        };
        let opens_pane = matches!(message, bulk::Message::Processing(_));
        let task = self.handle(Message::Bulk(message));
        // a row that the edit took away leaves the cursor on the next one
        self.bulk.move_cursor(&self.files, None);
        let then = match opens_pane {
            true => operate(stops()).map(Message::EnterProcessing),
            false => self.reveal_edited(),
        };

        Task::batch([task, then])
    }

    /// Gives the typing to `field` of the line under the cursor
    pub(super) fn enter_field(&mut self, field: Id) -> Task<Message> {
        self.entered = true;
        // the next key finds its place among the stops
        self.focus = Focus {
            at: field.clone(),
            ..Focus::table(match self.focus.seen {
                Seen::Shown => Seen::Shown,
                Seen::Placed | Seen::Hidden => Seen::Placed,
            })
        };

        Task::batch([operation::focus(field.clone()), reveal(field)])
    }

    /// Goes back to the line of a field that Enter or a pick is done with, or
    /// of a question that was answered, so that the keys of the table act on
    /// it again
    pub(super) fn leave_field(&mut self) -> Task<Message> {
        self.focus = Focus::table(self.focus.seen);
        self.bulk.move_cursor(&self.files, None);

        match self.focus.seen {
            Seen::Shown => self.reveal_edited(),
            Seen::Placed | Seen::Hidden => Task::none(),
        }
    }

    /// Scrolls the line under the cursor into view after an edit, or the
    /// question that the edit waits for. That stands under the last of the
    /// rows it is about
    fn reveal_edited(&self) -> Task<Message> {
        reveal(match self.bulk.waits() {
            true => bulk::answer_stop(OrderAnswer::Cancel),
            false => bulk::CURSOR,
        })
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
        if matches!(
            message,
            bulk::Message::Hover(..) | bulk::Message::PointerLeftMap
        ) {
            return;
        }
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
