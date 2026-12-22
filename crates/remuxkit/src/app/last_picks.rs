use std::mem;
use std::sync::{Arc, Mutex};

use iced::Task;
use remuxkit_core::encoder_parameters::SavedSet;
use remuxkit_core::last_picks::{EncodeOn, LastPicks, PickedSet};
use remuxkit_core::store::{Store, StoreError};
use remuxkit_core::tools::{DecodeOn, Devices};

use super::{App, Message};
use crate::user_store::in_the_store;
use crate::workbench::{self, EncodeOnFacts, EncodeOnPick, VideoEdit};

/// What the app remembers of the user's picks
#[derive(Debug, Default)]
pub(super) struct Picks {
    /// The picks since the app started. Once the survey has ended, those
    /// the store held at the start are among them
    picked: LastPicks,
    /// The picks no save has taken yet
    unsaved: Arc<Mutex<LastPicks>>,
}

/// The picks in the user's store. None for a store that does not read
pub(super) async fn read() -> LastPicks {
    let held = in_the_store(|store| store.read()).await;

    held.unwrap_or_default()
}

/// Puts the picks in `unsaved` over the ones in `store`. One save runs
/// at a time and takes the newest picks, so no older pick is saved last
fn save_in(store: &Store, unsaved: &Mutex<LastPicks>) -> Result<(), StoreError> {
    static ONE_SAVE: Mutex<()> = Mutex::new(());
    let _one_save = ONE_SAVE.lock();
    let picked = mem::take(&mut *unsaved.lock().expect("no holder panics"));
    store.update::<LastPicks>(|held| held.update(picked))?;

    Ok(())
}

impl App {
    /// Keeps what the survey found, and takes up `saved`, the picks the
    /// store held at the start. A pick made while the survey ran goes
    /// before them
    pub(super) fn on_devices_surveyed(&mut self, devices: Devices, mut saved: LastPicks) {
        saved.update(self.last_picks.picked.clone());
        let found = saved.found_on(&devices);

        if let Some(decode_on) = found.decode_on.clone() {
            self.tools.decode_on = decode_on;
        }
        if let Some(EncodeOn { encoder, gpu }) = found.encode_on.clone() {
            self.tools.encode_gpus.extend(gpu.map(|gpu| (encoder, gpu)));
            let facts = EncodeOnFacts {
                devices: Some(&devices),
                encode_gpus: &self.tools.encode_gpus,
                starts_on: encoder,
            };
            if let Some(pick) = facts.starting_pick() {
                self.workbench.start_encodes_on(pick);
            }
        }
        self.devices = Some(devices);
        self.last_picks.picked = found;
    }

    /// Has an encode start in the mode picked last. In expert mode it starts
    /// as the set picked last, while the app holds that set
    pub(super) fn sync_starting_line(&mut self) {
        let LastPicks {
            expert, saved_set, ..
        } = &self.last_picks.picked;
        let set = (saved_set.as_ref())
            .and_then(|set| self.saved_sets.find(set.codec, set.encoder, &set.name));

        self.workbench
            .start_lines_at(*expert == Some(true), set.cloned());
    }

    /// Keeps what `message` picks for the next encode, if it picks anything
    pub(super) fn keep_pick(&mut self, message: &workbench::Message) -> Task<Message> {
        match message {
            workbench::Message::PickEncodeOn(_, pick, _) => {
                // the GPU is the machine's, so it holds for every file
                if let Some(gpu) = &pick.gpu
                    && self.tools.encode_gpus.get(&pick.encoder) != Some(gpu)
                {
                    self.tools.encode_gpus.insert(pick.encoder, gpu.clone());
                    self.close_open_report();
                }

                self.keep_encode_on(pick)
            }
            workbench::Message::TakeSet(_, set) => self.keep_set(set),
            workbench::Message::VideoEdit(_, VideoEdit::Expert(on, _)) => self.keep_mode(*on),
            _ => Task::none(),
        }
    }

    pub(super) fn keep_decode_on(&mut self, decode_on: DecodeOn) -> Task<Message> {
        self.keep(LastPicks {
            decode_on: Some(decode_on),
            ..LastPicks::default()
        })
    }

    pub(super) fn keep_encode_on(&mut self, pick: &EncodeOnPick) -> Task<Message> {
        self.keep(LastPicks {
            encode_on: Some(EncodeOn {
                encoder: pick.encoder,
                gpu: pick.gpu.clone(),
            }),
            ..LastPicks::default()
        })
    }

    pub(super) fn keep_mode(&mut self, expert: bool) -> Task<Message> {
        self.keep(LastPicks {
            expert: Some(expert),
            ..LastPicks::default()
        })
    }

    pub(super) fn keep_set(&mut self, set: &SavedSet) -> Task<Message> {
        self.keep(LastPicks {
            saved_set: Some(PickedSet {
                codec: set.codec,
                encoder: set.encoder,
                name: set.name.clone(),
            }),
            ..LastPicks::default()
        })
    }

    /// Saves `pick` for the next start. When the save fails, the pick holds
    /// until the app closes
    fn keep(&mut self, pick: LastPicks) -> Task<Message> {
        self.last_picks.picked.update(pick.clone());
        let unsaved = Arc::clone(&self.last_picks.unsaved);
        unsaved.lock().expect("no holder panics").update(pick);

        Task::future(in_the_store(move |store| save_in(store, &unsaved))).discard()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use iced::widget::text_editor::{Action, Edit};
    use remuxkit_core::encoder_parameters::{SavedSets, read_line, table_of};
    use remuxkit_core::spec::{Intents, TrackRef, VideoCodec, VideoEncode, VideoEncoder};
    use remuxkit_core::testing::{hdr10, numbered_matroska_info};
    use remuxkit_core::tools::{DecodeGpu, DeviceCodec, EncodeDevice, Tools};

    use super::*;
    use crate::files::{FileId, Probe};
    use crate::workbench::{self, VideoEdit};

    const NVENC: VideoEncoder = VideoEncoder::Nvenc;
    /// Where the GPUs of `gpus` start HEVC. NVENC's own start is another
    const START: u8 = 14;

    /// GPUs that decode and run NVENC, the first by default
    fn gpus(names: &[&str]) -> Devices {
        let decodes = |(at, name): (usize, &&str)| DecodeGpu {
            name: name.to_string(),
            decodes_by_default: at == 0,
            codecs: vec![VideoCodec::Hevc],
            refused_codecs: Vec::new(),
        };
        let encodes = |(at, name): (usize, &&str)| EncodeDevice {
            gpu: Some(name.to_string()),
            encoder: NVENC,
            codecs: vec![DeviceCodec::own(VideoEncoder::Qsv, VideoCodec::Hevc)],
            refused_codecs: Vec::new(),
            encodes_by_default: at == 0,
        };

        Devices {
            decode_gpus: names.iter().enumerate().map(decodes).collect(),
            encode: names.iter().enumerate().map(encodes).collect(),
            ..Devices::default()
        }
    }

    fn gpu_b() -> DecodeOn {
        DecodeOn::Gpu("GPU B".to_owned())
    }

    fn nvenc_on_gpu_b() -> EncodeOnPick {
        EncodeOnPick {
            encoder: NVENC,
            gpu: Some("GPU B".to_owned()),
            codecs: vec![(VideoCodec::Hevc, START)],
        }
    }

    /// Opens a file with a video, and shows it
    fn open(app: &mut App, name: &str) -> FileId {
        let (id, _) = app.files.open(name.into());
        let probe = numbered_matroska_info(vec![hdr10(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new(name));
        let _ = app.update(Message::Select(id));

        id
    }

    /// The app with a video open, before its survey ends
    fn started() -> App {
        let mut app = App::new(Tools::default());
        open(&mut app, "m/in.mkv");

        app
    }

    /// `started` on a machine with `devices`, once the survey has ended
    fn started_on(devices: Devices, store: &Store) -> App {
        let mut app = started();
        let _ = app.update(Message::DevicesSurveyed(devices, store.read().unwrap()));

        app
    }

    /// Picks as the pickers do. Each pick starts a save
    fn pick(app: &mut App, message: workbench::Message) {
        let task = app.update(Message::Workbench(message));
        assert_eq!(task.units(), 1, "the save");
    }

    fn pick_decode_on(app: &mut App, decode_on: DecodeOn) {
        pick(app, workbench::Message::PickDecodeOn(decode_on));
    }

    fn pick_encode_on(app: &mut App, on: EncodeOnPick) {
        let track = TrackRef::input(0);
        pick(app, workbench::Message::PickEncodeOn(track, on, None));
    }

    /// What a save the app started does, on `store`
    fn save(app: &App, store: &Store) {
        save_in(store, &app.last_picks.unsaved).unwrap();
    }

    fn edit(app: &mut App, edit: VideoEdit) {
        let edit = workbench::Message::VideoEdit(TrackRef::input(0), edit);
        let _ = app.update(Message::Workbench(edit));
    }

    fn encode(app: &App) -> VideoEncode {
        let Probe::Ready(session) = &app.active_file().unwrap().probe else {
            unreachable!()
        };
        let set = session.edits().spec.transform(TrackRef::input(0));

        set.and_then(Intents::video_encode).unwrap()
    }

    /// The encoder and the quality of the video's encode, switched on now
    fn switched_on(app: &mut App) -> (VideoEncoder, Option<u8>) {
        edit(app, VideoEdit::Encode(true));
        let encode = encode(app);

        (encode.encoder, encode.settings.quality())
    }

    /// The line of the video's encode, and the saved set it is. `None` in
    /// simple mode
    fn line(app: &App) -> Option<(String, Option<String>)> {
        let encode = encode(app);
        let set = encode.settings.saved_set().map(str::to_owned);

        encode.expert_line().map(|line| (line, set))
    }

    fn is(line: &str, set: Option<&str>) -> Option<(String, Option<String>)> {
        Some((line.to_owned(), set.map(str::to_owned)))
    }

    /// A set of the CPU's encoder of `codec`
    fn set(name: &str, codec: VideoCodec, line: &str) -> SavedSet {
        let table = table_of(codec, VideoEncoder::Cpu).unwrap();

        SavedSet::new(name, table, read_line(table, line).unwrap()).unwrap()
    }

    /// Makes `sets` the app's saved sets, as a read of the store does
    fn hold(app: &mut App, sets: &[&SavedSet]) {
        let mut held = SavedSets::default();
        for set in sets {
            held.save((*set).clone());
        }
        let _ = app.update(Message::SavedSets(Ok(held)));
    }

    /// `started_on` a machine without a GPU, once `sets` are read too
    fn started_with(sets: &[&SavedSet], store: &Store) -> App {
        let mut app = started_on(Devices::default(), store);
        hold(&mut app, sets);

        app
    }

    /// Opens the video's PROCESSING with its encode in expert mode, and
    /// takes `set` there
    fn take(app: &mut App, set: &SavedSet) {
        let track = TrackRef::input(0);
        let pane = workbench::Message::Processing(Some(workbench::Scope::Track(track)));
        let _ = app.update(Message::Workbench(pane));
        edit(app, VideoEdit::Encode(true));
        edit(app, VideoEdit::Codec(set.codec, None));
        let expert = workbench::Message::VideoEdit(track, VideoEdit::Expert(true, None));
        for picked in [expert, workbench::Message::TakeSet(track, set.clone())] {
            // a new line starts a trial of itself too
            let _ = app.update(Message::Workbench(picked.clone()));
            pick(app, picked);
        }
    }

    #[test]
    fn picks_hold_after_a_restart_while_their_gpu_is_there() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let both = || gpus(&["GPU A", "GPU B"]);
        let mut app = started_on(both(), &store);
        pick_decode_on(&mut app, gpu_b());
        pick_encode_on(&mut app, nvenc_on_gpu_b());
        save(&app, &store);

        let mut app = started_on(both(), &store);
        assert_eq!(app.tools.decode_on, gpu_b());
        assert_eq!(app.tools.encode_gpus[&NVENC], "GPU B");
        assert_eq!(switched_on(&mut app), (NVENC, Some(START)));

        // a job fails on a GPU that is named and not there. NVENC still
        // runs on GPU A
        let mut app = started_on(gpus(&["GPU A"]), &store);
        assert_eq!(app.tools.decode_on, DecodeOn::Default);
        assert!(app.tools.encode_gpus.is_empty());
        assert_eq!(switched_on(&mut app).0, NVENC);
        let mut app = started_on(Devices::default(), &store);
        assert_eq!(switched_on(&mut app).0, VideoEncoder::Cpu);

        let app = started_on(both(), &store);
        assert_eq!(app.tools.decode_on, gpu_b(), "GPU B is back");
        assert_eq!(app.tools.encode_gpus[&NVENC], "GPU B");
    }

    #[test]
    fn a_pick_made_while_the_survey_runs_goes_before_the_saved_one() {
        let mut app = started();
        // to the CPU and back to the automatic pick
        pick_decode_on(&mut app, DecodeOn::Cpu);
        pick_decode_on(&mut app, DecodeOn::Default);
        pick_encode_on(&mut app, EncodeOnPick::CPU);

        let saved = LastPicks {
            decode_on: Some(gpu_b()),
            encode_on: Some(EncodeOn {
                encoder: NVENC,
                gpu: Some("GPU B".to_owned()),
            }),
            ..LastPicks::default()
        };
        let surveyed = Message::DevicesSurveyed(gpus(&["GPU A", "GPU B"]), saved);
        let _ = app.update(surveyed);

        assert_eq!(app.tools.decode_on, DecodeOn::Default);
        assert_eq!(switched_on(&mut app).0, VideoEncoder::Cpu);
    }

    #[test]
    fn a_save_leaves_what_another_remuxkit_picked_since() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let (mut one, mut other) = (started(), started());

        pick_decode_on(&mut one, DecodeOn::Cpu);
        save(&one, &store);
        pick_decode_on(&mut other, gpu_b());
        save(&other, &store);
        pick_encode_on(&mut one, EncodeOnPick::CPU);
        save(&one, &store);

        let held = store.read::<LastPicks>().unwrap();
        assert_eq!(held.decode_on, Some(gpu_b()));
        assert_eq!(held.encode_on.unwrap().encoder, VideoEncoder::Cpu);
    }

    #[test]
    fn an_encode_starts_in_the_mode_and_at_the_set_picked_last() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let grain = set("grain", VideoCodec::Hevc, "--crf 17 --no-sao");
        let mut app = started_with(&[&grain], &store);
        take(&mut app, &grain);
        save(&app, &store);

        let mut app = started_with(&[&grain], &store);
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--crf 17 --no-sao", Some("grain")));

        // simple mode is remembered too, and leaves the set for later
        edit(&mut app, VideoEdit::Expert(false, None));
        save(&app, &store);
        let mut app = started_with(&[&grain], &store);
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), None);
        edit(&mut app, VideoEdit::Expert(true, None));
        assert_eq!(line(&app), is("--crf 17 --no-sao", Some("grain")));
    }

    #[test]
    fn a_set_is_taken_as_it_is_now_and_a_removed_one_is_not() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        let mut app = started_with(&[&grain], &store);
        take(&mut app, &grain);
        save(&app, &store);

        let changed = set("grain", VideoCodec::Hevc, "--crf 19");
        let mut app = started_with(&[&changed], &store);
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--crf 19", Some("grain")));

        let mut app = started_with(&[], &store);
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--preset slow --crf 18", None));
    }

    #[test]
    fn a_set_waits_for_its_own_codec() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let film = set("film", VideoCodec::Av1, "--crf 30");
        let mut app = started_with(&[&film], &store);
        take(&mut app, &film);
        assert_eq!(line(&app), is("--crf 30", Some("film")));
        save(&app, &store);

        let mut app = started_with(&[&film], &store);
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--preset slow --crf 18", None));
        edit(&mut app, VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(line(&app), is("--crf 30", Some("film")));
    }

    #[test]
    fn a_set_starts_no_line_of_another_encoder() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        let mut app = started_with(&[&grain], &store);
        take(&mut app, &grain);

        let nvenc = VideoEdit::EncodeOn(nvenc_on_gpu_b(), None);
        edit(&mut app, nvenc);

        let (of_nvenc, _) = line(&app).unwrap();
        assert!(!of_nvenc.contains("crf"), "{of_nvenc}");
    }

    #[test]
    fn a_line_no_one_typed_starts_again_as_the_set_used_since() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        let film = set("film", VideoCodec::Hevc, "--crf 20");
        let mut app = started_with(&[&grain, &film], &store);
        take(&mut app, &grain);
        let one = open(&mut app, "m/one.mkv");
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--crf 17", Some("grain")));
        edit(&mut app, VideoEdit::Encode(false));

        open(&mut app, "m/two.mkv");
        take(&mut app, &film);
        let _ = app.update(Message::Select(one));
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--crf 20", Some("film")));

        edit(&mut app, VideoEdit::Encode(false));
        hold(&mut app, &[&set("film", VideoCodec::Hevc, "--crf 21")]);
        edit(&mut app, VideoEdit::Encode(true));
        assert_eq!(line(&app), is("--crf 21", Some("film")));
    }

    #[test]
    fn of_two_equal_sets_the_line_starts_as_the_one_used() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let film = set("film", VideoCodec::Hevc, "--crf 17");
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        for used in [&film, &grain] {
            let mut app = started_with(&[&film, &grain], &store);
            take(&mut app, used);
            open(&mut app, "m/one.mkv");
            edit(&mut app, VideoEdit::Encode(true));

            assert_eq!(line(&app), is("--crf 17", Some(&used.name)));
        }
    }

    #[test]
    fn a_line_of_the_tracks_own_goes_before_the_set() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        let mut app = started_with(&[&grain], &store);
        take(&mut app, &grain);
        for typed in " --no-sao".chars() {
            let action = Action::Edit(Edit::Insert(typed));
            let typed = workbench::Message::EncoderLine(TrackRef::input(0), action);
            let _ = app.update(Message::Workbench(typed));
        }
        let own = is("--crf 17 --no-sao", None);
        assert_eq!(line(&app), own);

        edit(&mut app, VideoEdit::Encode(false));
        edit(&mut app, VideoEdit::Encode(true));

        assert_eq!(line(&app), own);
    }
}
