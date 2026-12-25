//! The detections of black bars

use std::path::Path;
use std::sync::Arc;

use iced::Task;
use remuxkit_core::error::Error;
use remuxkit_core::probe;
use remuxkit_core::spec::{PictureCrop, TrackRef};

use super::{App, Message};
use crate::files::{CropDetection, FileEntry, FileId, Probe};
use crate::workbench::{self, VideoEdit};

/// The file that `track` of `file` is read from
fn source_of(file: &FileEntry, track: TrackRef) -> Option<&Path> {
    let Probe::Ready(session) = &file.probe else {
        return None;
    };

    session.edits().spec.source_path(track.source)
}

impl App {
    /// Starts to detect the crop of `track` of the open file
    pub(super) fn detect_crop(&mut self, track: TrackRef) -> Task<Message> {
        let Some(id) = self.shown.file() else {
            return Task::none();
        };
        let Some(file) = self.files.get_mut(id).filter(|file| !file.held_by_job()) else {
            return Task::none();
        };
        let Probe::Ready(session) = &file.probe else {
            return Task::none();
        };
        let source = session.context().sources.get(track.source);
        let Some((source, path)) = source.zip(source_of(file, track)) else {
            return Task::none();
        };
        let Some(video) = source.video(track.id).cloned() else {
            return Task::none();
        };

        let duration = (video.common.duration_secs).or(source.container.duration_secs);
        let (tools, path) = (self.tools.clone(), path.to_owned());
        let read = path.clone();
        file.set_crop_detection(track, Some(CropDetection::Running));
        let detect = async move {
            let found = probe::detect_crop(&tools, &read, &video, duration).await;
            found.map_err(Arc::new)
        };

        Task::perform(detect, move |found| {
            Message::CropDetected(id, track, path.clone(), found)
        })
    }

    /// Gives `track` of the file what its detection `found` in `path`. A
    /// failed one leaves the crop as it is
    pub(super) fn crop_detected(
        &mut self,
        id: FileId,
        track: TrackRef,
        path: &Path,
        found: Result<Option<PictureCrop>, Arc<Error>>,
    ) {
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        // Reset all forgets a running detection, and the track's
        // place may since hold a track of another file
        let running = matches!(
            file.crop_detections.get(&track),
            Some(CropDetection::Running)
        );
        if !running || source_of(file, track) != Some(path) {
            return;
        }
        let crop = match found {
            Ok(crop) => crop,
            Err(error) => {
                file.set_crop_detection(track, Some(CropDetection::Failed(error)));
                return;
            }
        };

        file.set_crop_detection(track, None);
        let start = self.workbench.encode_start();
        let is_encoded = file.crop_of(track).is_some();
        let Some(session) = file.editable().filter(|_| is_encoded) else {
            return;
        };
        session.edit(|context, edits| {
            workbench::edit_video(start, edits, context, track, VideoEdit::Crop(crop));
        });
        file.set_crop_detection(track, crop.is_none().then_some(CropDetection::NoBars));
    }
}
