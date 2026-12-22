//! The detections of black bars. They run one at a time, since each reads
//! its file in many places, and those of a season would crowd the disk

use std::path::Path;
use std::sync::Arc;

use iced::Task;
use remuxkit_core::error::Error;
use remuxkit_core::probe::{self, VideoTrack};
use remuxkit_core::spec::{PictureCrop, TrackRef};

use super::update::editing;
use super::{App, Message};
use crate::bulk::Before;
use crate::files::{CropDetection, FileEntry, FileId, Probe};
use crate::workbench::{self, VideoEdit};

/// The video track that `track` names in `file`, how long it is, and the
/// file it is read from
fn source_of(file: &FileEntry, track: TrackRef) -> Option<(&VideoTrack, Option<f64>, &Path)> {
    let Probe::Ready(session) = &file.probe else {
        return None;
    };
    let source = session.context().sources.get(track.source)?;
    let video = source.video(track.id)?;
    let duration = (video.common.duration_secs).or(source.container.duration_secs);

    Some((
        video,
        duration,
        session.edits().spec.source_path(track.source)?,
    ))
}

impl App {
    /// Starts the detection that waits first, unless one runs
    pub(super) fn sync_crop_detections(&mut self) -> Task<Message> {
        loop {
            let mut waiting = None;
            for file in self.files.iter() {
                for (track, detection) in &file.crop_detections {
                    match detection {
                        CropDetection::Running => return Task::none(),
                        CropDetection::Waiting => {
                            waiting = waiting.or(Some((file.id, *track)));
                        }
                        CropDetection::NoBars | CropDetection::Failed(_) => {}
                    }
                }
            }
            let Some((id, track)) = waiting else {
                return Task::none();
            };
            if let Some(task) = self.start_crop_detection(id, track) {
                return task;
            }
        }
    }

    /// `None` for a track that is no longer there
    fn start_crop_detection(&mut self, id: FileId, track: TrackRef) -> Option<Task<Message>> {
        let file = self.files.get_mut(id)?;
        let source = source_of(file, track);
        let source =
            source.map(|(video, duration, path)| (video.clone(), duration, path.to_owned()));
        let running = source.is_some().then_some(CropDetection::Running);
        file.set_crop_detection(track, running);

        let (video, duration, path) = source?;
        let (tools, read) = (self.tools.clone(), path.clone());
        let detect = async move {
            let found = probe::detect_crop(&tools, &read, &video, duration).await;
            found.map_err(Arc::new)
        };

        Some(Task::perform(detect, move |found| {
            Message::CropDetected(id, track, path.clone(), found)
        }))
    }

    /// Gives `track` of the file the crop that its detection `found` in
    /// `path`. A failed one leaves the crop as it is
    pub(super) fn crop_detected(
        &mut self,
        id: FileId,
        track: TrackRef,
        path: &Path,
        found: Result<Option<PictureCrop>, Arc<Error>>,
    ) -> Task<Message> {
        let Some(file) = self.files.get_mut(id) else {
            return Task::none();
        };
        // Reset all forgets a running detection, and the track's
        // place may since hold a track of another file
        let running = matches!(
            file.crop_detections.get(&track),
            Some(CropDetection::Running)
        );
        let of_this_source = source_of(file, track).is_some_and(|(_, _, source)| source == path);
        if !running || !of_this_source {
            return Task::none();
        }

        let crop = match found {
            Ok(crop) => crop,
            Err(error) => {
                file.set_crop_detection(track, Some(CropDetection::Failed(error)));
                return Task::none();
            }
        };
        file.set_crop_detection(track, crop.is_none().then_some(CropDetection::NoBars));

        let before = (self.bulk.holds(id)).then(|| Before::of(&self.files, &[id], false));
        let task = match editing(&mut self.files, Some(id)) {
            Some(session) => session
                .edit(|context, edits| {
                    let edit = VideoEdit::Crop(crop);
                    let message = workbench::Message::VideoEdit(track, edit);
                    workbench::update(&mut self.workbench, edits, context, message)
                })
                .map(Message::Workbench),
            None => Task::none(),
        };
        if let Some(before) = before {
            self.bulk.undo.note_found(&mut self.files, before);
        }

        task
    }
}
