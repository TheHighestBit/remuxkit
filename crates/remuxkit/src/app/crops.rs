//! The detections of black bars. They run one at a time, since each reads
//! its file in many places, and those of a season would crowd the disk

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use iced::Task;
use remuxkit_core::error::Error;
use remuxkit_core::probe::{self, VideoTrack};
use remuxkit_core::spec::{PictureCrop, TrackRef};

use super::{App, Message};
use crate::bulk::Before;
use crate::files::{CropDetection, DetectPress, FileEntry, FileId, Probe};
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
                        CropDetection::Found(_)
                        | CropDetection::NoBars
                        | CropDetection::Failed(_) => {}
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

    /// Takes what the detection of `track` of the file `found` in `path`. A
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
        let of_this_source = source_of(file, track).is_some_and(|(_, _, source)| source == path);
        if running && of_this_source {
            let ended = found.map_or_else(CropDetection::Failed, CropDetection::Found);
            file.set_crop_detection(track, Some(ended));
        }
    }

    /// Gives the tracks of each press of `Detect` the crops that were found,
    /// once the last of its detections has ended. Crops that came one by one
    /// would leave a season cropped in part by an edit in between
    pub(super) fn give_found_crops(&mut self) {
        let mut reading: Vec<DetectPress> = Vec::new();
        let mut found: BTreeMap<DetectPress, Vec<(FileId, TrackRef)>> = BTreeMap::new();
        for file in self.files.iter() {
            for (track, detection) in &file.crop_detections {
                match detection {
                    CropDetection::Found(_) => {
                        let tracks = found.entry(file.detect_press).or_default();
                        tracks.push((file.id, *track));
                    }
                    other if other.is_reading() => reading.push(file.detect_press),
                    _ => {}
                }
            }
        }

        found.retain(|press, _| !reading.contains(press));
        for (press, tracks) in found {
            let together: Vec<FileId> = (self.files.iter().map(|file| file.id))
                .filter(|file| self.bulk.holds(*file) && tracks.iter().any(|(of, _)| of == file))
                .collect();
            let before = Before::of(&self.files, &together, false);
            for (file, track) in tracks {
                self.give_found_crop(file, track, press);
            }
            self.bulk.undo.note(&mut self.files, before);
        }
    }

    /// Gives `track` of the file what its detection of `press` found. A
    /// track that the edits of many files were told to ignore since gets
    /// nothing, nor does one that is no longer encoded
    fn give_found_crop(&mut self, id: FileId, track: TrackRef, press: DetectPress) {
        let Some(file) = self.files.get_mut(id) else {
            return;
        };
        let Some(CropDetection::Found(crop)) = file.crop_detections.remove(&track) else {
            return;
        };
        let start = self.workbench.encode_start();
        let is_encoded = file.crop_of(track).is_some();
        let Some(session) = file.editable().filter(|_| is_encoded) else {
            return;
        };
        if press.for_many && session.edits().ignored.contains(&track) {
            return;
        }

        session.edit(|context, edits| {
            workbench::edit_video(start, edits, context, track, VideoEdit::Crop(crop));
        });
        file.set_crop_detection(track, crop.is_none().then_some(CropDetection::NoBars));
    }
}
