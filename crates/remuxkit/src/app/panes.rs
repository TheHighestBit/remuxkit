use super::App;
use iced::widget::pane_grid;

const RAIL_MIN_WIDTH: f32 = 220.0;
const WORKBENCH_MIN_WIDTH: f32 = 540.0;
/// The divider between panes
pub(super) const PANE_SPACING: f32 = 1.0;
/// The drag backstop; the rails' widths are held by `clamp_panes`
pub(super) const PANE_MIN_SIZE: f32 = 120.0;
/// The jobs pane's share of the right rail when QUEUE first opens under it
pub(super) const QUEUE_RATIO: f32 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Pane {
    Files,
    Workbench,
    Jobs,
    /// Under Jobs while jobs run or wait
    Queue,
}

impl App {
    /// Open the QUEUE pane while jobs run or wait, at the height it last had
    pub(super) fn sync_queue_pane(&mut self) {
        let wanted = !self.lineup().is_empty();
        match self.queue_split {
            None if wanted => {
                if let Some(jobs) = self.pane_of(Pane::Jobs)
                    && let Some((_, split)) =
                        self.panes
                            .split(pane_grid::Axis::Horizontal, jobs, Pane::Queue)
                {
                    self.panes.resize(split, self.queue_ratio);
                    self.queue_split = Some(split);
                }
            }
            Some(_) if !wanted => {
                if let Some(queue) = self.pane_of(Pane::Queue) {
                    self.panes.close(queue);
                }
                self.queue_split = None;
            }
            _ => {}
        }
    }

    pub(super) fn pane_of(&self, which: Pane) -> Option<pane_grid::Pane> {
        self.panes
            .iter()
            .find(|(_, pane)| **pane == which)
            .map(|(id, _)| *id)
    }

    /// Hold the workbench at [`WORKBENCH_MIN_WIDTH`]
    pub(super) fn clamp_panes(&mut self) {
        let pane_grid::Node::Split {
            id: outer,
            ratio: files,
            b: rest,
            ..
        } = self.panes.layout().clone()
        else {
            return;
        };

        let pane_grid::Node::Split {
            id: inner,
            ratio: workbench,
            ..
        } = *rest
        else {
            return;
        };

        let (files, workbench) = clamp_ratios(self.width, files, workbench);
        self.panes.resize(outer, files);
        self.panes.resize(inner, workbench);
    }
}

/// The split ratios that keep every pane at its floor in a window `width`
/// wide: `files` splits files | rest, `workbench` splits workbench | jobs.
/// A range is left alone when the window is too narrow to honour it
fn clamp_ratios(width: f32, files: f32, workbench: f32) -> (f32, f32) {
    let clamp = |ratio: f32, lo: f32, hi: f32| if lo <= hi { ratio.clamp(lo, hi) } else { ratio };

    let files = clamp(
        files,
        RAIL_MIN_WIDTH / width,
        1.0 - (WORKBENCH_MIN_WIDTH + RAIL_MIN_WIDTH + 2.0 * PANE_SPACING) / width,
    );
    let rest = (1.0 - files) * width - PANE_SPACING;
    let workbench = clamp(
        workbench,
        WORKBENCH_MIN_WIDTH / rest,
        1.0 - RAIL_MIN_WIDTH / rest,
    );

    (files, workbench)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::MIN_WINDOW_SIZE;

    /// Pane widths in pixels for a pair of ratios, as the grid lays them out
    fn widths(width: f32, files: f32, workbench: f32) -> (f32, f32, f32) {
        let files_px = files * width;
        let rest = width - files_px - PANE_SPACING;
        let workbench_px = workbench * rest;
        (files_px, workbench_px, rest - workbench_px - PANE_SPACING)
    }

    #[test]
    fn default_split_is_left_alone() {
        assert_eq!(clamp_ratios(1440.0, 0.2, 0.75), (0.2, 0.75));
    }

    #[test]
    fn workbench_keeps_its_floor() {
        // the files rail dragged wide
        let (f, w) = clamp_ratios(1440.0, 0.6, 2.0 / 3.0);
        let (files, workbench, jobs) = widths(1440.0, f, w);
        assert!(
            workbench >= WORKBENCH_MIN_WIDTH - 0.5,
            "workbench {workbench}"
        );
        assert!(jobs >= RAIL_MIN_WIDTH - 0.5, "jobs {jobs}");
        assert!(files < 0.6 * 1440.0, "the files rail gave way");

        // the jobs rail dragged wide
        let (f, w) = clamp_ratios(1440.0, 0.25, 0.2);
        let (_, workbench, _) = widths(1440.0, f, w);
        assert!(
            workbench >= WORKBENCH_MIN_WIDTH - 0.5,
            "workbench {workbench}"
        );

        // the window shrunk with wide rails
        let (f, w) = clamp_ratios(MIN_WINDOW_SIZE.width, 0.4, 0.5);
        let (files, workbench, jobs) = widths(MIN_WINDOW_SIZE.width, f, w);
        assert!(
            workbench >= WORKBENCH_MIN_WIDTH - 0.5,
            "workbench {workbench}"
        );
        assert!(files >= RAIL_MIN_WIDTH - 0.5 && jobs >= RAIL_MIN_WIDTH - 0.5);
    }

    #[test]
    fn too_narrow_a_window_is_left_to_the_grid() {
        // nothing fits: the ratios pass through and the grid's min_size rules
        assert_eq!(clamp_ratios(600.0, 0.3, 0.5), (0.3, 0.5));
    }
}
