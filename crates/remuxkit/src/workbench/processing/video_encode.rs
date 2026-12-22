use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, text, text_editor, text_input};
use iced::{Center, Fill, Shrink};
use remuxkit_core::encoder_parameters::{SavedSet, SavedSets};
use remuxkit_core::probe::VideoTrack;
use remuxkit_core::spec::{
    EncoderSettings, Intents, NvencPreset, PictureCrop, Preset, QualityScale, SVT_AV1_PARALLELISM,
    ScaleToFit, TrackRef, VideoCodec, VideoEncode, VideoEncoder, X265Preset,
    expert_parameter_problems,
};
use remuxkit_core::tools::EncodeDevice;

use super::many::said_of;
use super::{
    EncodeOnPick, MIXED, Side, VideoEdit, alike, fact, number, number_input, offered_to_all,
};
use crate::files::{CropDetection, Edits, LineStanding, LineSubject, LineTrial};
use crate::focus::{Area as FocusArea, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets::{self, Picker, Tone};
use crate::workbench::Message;
use crate::workbench::labels::codec_label;

/// An encode to `codec` by `encoder`, at the preset the section starts it
/// at. Its quality is `quality_start`, else the start of the encoder's own
/// scale. SVT-AV1 picks its level of parallelism. It has no crop and no
/// scale
fn starting_encode_to(
    codec: VideoCodec,
    encoder: VideoEncoder,
    quality_start: Option<u8>,
) -> VideoEncode {
    let quality = quality_start.unwrap_or(encoder.quality_scale(codec).start);

    VideoEncode {
        codec,
        encoder,
        settings: EncoderSettings::simple(quality, encoder.default_preset(codec)),
        crop: None,
        scale: None,
        fel: None,
    }
}

/// The settings the quality, the preset and the parallelism start
/// `encode` at, as `starting_encode_to` has them
pub(super) fn starting_settings(
    encode: &VideoEncode,
    quality_start: Option<u8>,
) -> EncoderSettings {
    starting_encode_to(encode.codec, encode.encoder, quality_start).settings
}

/// `restarted`, in expert mode when `before` was. Its line is then the
/// one its settings start at
fn in_the_mode_of(before: &VideoEncode, mut restarted: VideoEncode) -> VideoEncode {
    if matches!(before.settings, EncoderSettings::Expert { .. }) {
        restarted.settings = EncoderSettings::expert(restarted.parameters());
    }

    restarted
}

/// The field of an encode's line of parameters
#[derive(Debug)]
pub(crate) struct LineField {
    content: text_editor::Content,
    /// What the text stands for: the encode it was written from, or the
    /// encode it last read into
    shows: LineSubject,
    /// What keeps a job from running with the text, a sentence for each:
    /// why it does not read, or what the encoder's table has against its
    /// parameters
    problems: Vec<String>,
    /// Whether the text reads as a line
    reads: bool,
    /// The name of the saved set the line last came from, or was last
    /// saved as, when the field last followed the edits
    last_set: Option<String>,
    /// The field is of tracks whose lines differ, and is empty until one is
    /// typed for them all
    differs: bool,
}

impl LineField {
    /// The field of tracks whose lines differ, all of the encoder of
    /// `shows`
    fn of_differing(shows: LineSubject) -> LineField {
        LineField {
            content: text_editor::Content::new(),
            shows,
            problems: Vec::new(),
            reads: false,
            last_set: None,
            differs: true,
        }
    }

    pub(crate) fn text(&self) -> String {
        self.content.text()
    }

    #[cfg(test)]
    pub(crate) fn problems(&self) -> &[String] {
        &self.problems
    }

    /// Does `action` in the field. Returns whether it changed the text
    pub(crate) fn perform(&mut self, action: text_editor::Action) -> bool {
        let before = action.is_edit().then(|| self.text());
        self.content.perform(action);

        before.is_some_and(|before| before != self.text())
    }

    /// Notes that the text now stands for `subject`, the encode it was
    /// read into
    pub(crate) fn now_shows(&mut self, subject: LineSubject) {
        self.shows = subject;
    }

    /// What the text stands for. Its parameters are those of the text
    /// while the text reads, else those of the text that read last
    pub(crate) fn subject(&self) -> &LineSubject {
        &self.shows
    }

    /// Whether the lines of its tracks differ, which leaves it empty
    pub(crate) fn differs(&self) -> bool {
        self.differs
    }

    /// Whether the text read as a line when the field last followed the
    /// edits
    pub(crate) fn reads(&self) -> bool {
        self.reads
    }

    /// The set among `sets`, of the sets of the line's encoder, whose
    /// parameters the line gives. Where several sets hold them, it is the
    /// set the line last came from or was saved as, or else the first.
    /// `None` for a line that does not read
    pub(crate) fn saved_set<'s>(&self, sets: &'s SavedSets) -> Option<&'s SavedSet> {
        let last = self.last_set.as_deref();

        self.shows.saved_set(sets, last).filter(|_| self.reads)
    }

    /// How the line of `track` stands. `trial` is the trial of the file's
    /// lines. What the field itself has against its text comes before the
    /// trial's word
    pub(crate) fn standing(&self, track: TrackRef, trial: Option<&LineTrial>) -> LineStanding {
        if !self.problems.is_empty() {
            return LineStanding::Refused(self.problems.clone());
        }

        trial.map_or(LineStanding::Quiet, |trial| trial.at_line(track))
    }
}

/// The field of an encode's line of parameters, and how the line stands
#[derive(Debug)]
pub(crate) struct ShownLine<'a> {
    pub(crate) field: &'a LineField,
    pub(crate) standing: LineStanding,
}

/// What the encode section shows of an encode in expert mode
#[derive(Debug)]
pub(super) struct ExpertFacts<'a, 's> {
    pub(super) line: ShownLine<'a>,
    /// The saved sets of every encoder
    pub(super) saved_sets: &'s SavedSets,
    /// Whether the page of every parameter opens from here
    pub(super) has_page: bool,
}

/// A saved set as a picker of saved sets lists it, by its name
#[derive(Debug, Clone)]
pub(crate) struct Listed(SavedSet);

impl PartialEq for Listed {
    fn eq(&self, other: &Listed) -> bool {
        self.0.name == other.0.name
    }
}

impl std::fmt::Display for Listed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.name)
    }
}

/// The picker of the saved sets of the encoder of `field`'s line, among
/// `sets`. It shows a set while the line gives that set's parameters, and
/// says `None` else. An encoder without sets has the picker too, and its
/// list is empty. The keys reach the picker as the stop `stop`
pub(crate) fn saved_picker<'a, 'f, Message>(
    field: &LineField,
    sets: &SavedSets,
    stop: (FocusArea, Id),
    focus: &'f Focus,
    on_pick: impl Fn(SavedSet) -> Message + 'a,
) -> Picker<'a, 'f, Listed, Message> {
    let LineSubject { codec, encoder, .. } = field.subject();
    let listed = (sets.of(*codec, *encoder).cloned().map(Listed)).collect();
    let shown = field.saved_set(sets).cloned().map(Listed);

    widgets::picker(focus, stop, listed, shown, move |Listed(set)| on_pick(set))
        .placeholder("none")
        .without_steps()
}

/// The field of the line of the encode of `track` in `edits`. `None` for
/// an encode that is not in expert mode. `field` is the pane's own. It
/// stays while its text stands for the encode, so what is typed and the
/// cursor stay in place. A new field holds the line as it was typed for
/// the encode, else the encode's parameters as a line
pub(crate) fn line_field(
    field: Option<LineField>,
    edits: &Edits,
    track: TrackRef,
) -> Option<LineField> {
    let encode = edits
        .spec
        .transform(track)
        .and_then(Intents::video_encode)?;
    let subject = LineSubject::of_encode(&encode)?;
    let typed = edits.typed_line(track);
    let typed = typed.filter(|typed| typed.stands_for == subject);
    let content = match field.filter(|field| field.shows == subject) {
        Some(field) => field.content,
        None => {
            let text = match typed {
                Some(typed) => typed.text.clone(),
                None => encode.expert_line()?,
            };
            text_editor::Content::with_text(&text)
        }
    };
    let unread = typed.and_then(|typed| typed.problem.clone());
    let reads = unread.is_none();
    let problems = match unread {
        Some(unread) => vec![unread],
        None => expert_parameter_problems(&encode),
    };

    let last_set = edits.last_set(track, &subject).map(str::to_owned);

    Some(LineField {
        content,
        shows: subject,
        problems,
        reads,
        last_set,
        differs: false,
    })
}

/// The field of the line that `tracks`, a track of each of these edits,
/// share, as `line_field` gives it for one. It is empty while their lines
/// differ. `None` without a track, and unless every encode is in expert mode
/// and by one encoder
pub(crate) fn line_field_of_many(
    field: Option<LineField>,
    tracks: &[(&Edits, TrackRef)],
) -> Option<LineField> {
    let (first, track) = tracks.first()?;
    let lines: Option<Vec<(LineSubject, Option<&str>)>> = (tracks.iter())
        .map(|(edits, track)| {
            let subject = LineSubject::of(&edits.spec, *track)?;
            let typed = edits.typed_line(*track);
            let typed = typed.filter(|typed| typed.stands_for == subject);
            Some((subject, typed.map(|typed| typed.text.as_str())))
        })
        .collect();
    let lines = lines?;
    alike(lines.iter().map(|(of, _)| (of.codec, of.encoder)))?;

    let field = field.filter(|field| !field.differs);
    match alike(lines.iter()) {
        Some(_) => line_field(field, first, *track),
        None => lines
            .into_iter()
            .next()
            .map(|(subject, _)| LineField::of_differing(subject)),
    }
}

/// The encode the switch starts a track at, on the `Encode on` entry
/// `pick`. It is HEVC, at the entry's start of HEVC, else at the encoder's
/// start
pub(super) fn starting_encode(pick: &EncodeOnPick) -> VideoEncode {
    let hevc = VideoCodec::Hevc;

    starting_encode_to(hevc, pick.encoder, pick.quality_start(hevc))
}

/// `encode` with the `Encode on` entry `pick` picked. An entry without the
/// encode's codec restarts the encode at HEVC first. The quality goes to
/// the entry's start for the codec, else to the encoder's start. The
/// preset goes to the encoder's start, and the level of parallelism to
/// SVT-AV1's own pick. The crop, the size and the FEL use stay
pub(super) fn restart_at_encoder(encode: &VideoEncode, pick: &EncodeOnPick) -> VideoEncode {
    let encode = if pick.encodes(encode.codec) {
        encode
    } else {
        &restart_at_codec(encode, VideoCodec::Hevc, None)
    };
    let quality_start = pick.quality_start(encode.codec);
    let restarted = VideoEncode {
        crop: encode.crop,
        scale: encode.scale,
        fel: encode.fel,
        ..starting_encode_to(encode.codec, pick.encoder, quality_start)
    };

    in_the_mode_of(encode, restarted)
}

/// `encode` with `codec` picked. The quality goes back to `quality_start`,
/// the start of `codec` on the GPU the encode runs on, else to the
/// encoder's start. The preset goes back to the encoder's start, and the
/// level of parallelism to SVT-AV1's own pick. The encoder, the crop and
/// the size stay. A choice to bake the FEL or to encode the base layer
/// alone stays too
pub(super) fn restart_at_codec(
    encode: &VideoEncode,
    codec: VideoCodec,
    quality_start: Option<u8>,
) -> VideoEncode {
    let restarted = VideoEncode {
        crop: encode.crop,
        scale: encode.scale,
        fel: encode.fel,
        ..starting_encode_to(codec, encode.encoder, quality_start)
    };

    in_the_mode_of(encode, restarted)
}

/// An entry of the parallelism picker: a level of SVT-AV1's, or `None` for
/// SVT-AV1's own pick
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParallelismChoice(Option<u8>);

impl std::fmt::Display for ParallelismChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(level) => write!(f, "{level}"),
            None => f.write_str("auto"),
        }
    }
}

/// The entries of the parallelism picker: `auto`, then each of SVT-AV1's
/// levels, the lowest first
fn offered_parallelism() -> Vec<ParallelismChoice> {
    let levels = SVT_AV1_PARALLELISM.map(Some);

    std::iter::once(None)
        .chain(levels)
        .map(ParallelismChoice)
        .collect()
}

/// The presets the preset picker offers for `codec` on `encoder`, the
/// fastest first. x265 gets `fast` to `veryslow`, SVT-AV1 gets 10 to 2,
/// and NVENC gets `p4` to `p7`. Empty for an encoder without presets. The
/// spec takes every preset the encoder has
fn offered_presets(encoder: VideoEncoder, codec: VideoCodec) -> Vec<Preset> {
    match (encoder, codec) {
        (VideoEncoder::Cpu, VideoCodec::Hevc) => {
            let usual = [
                X265Preset::Fast,
                X265Preset::Medium,
                X265Preset::Slow,
                X265Preset::Slower,
                X265Preset::VerySlow,
            ];
            usual.map(Preset::X265).to_vec()
        }
        (VideoEncoder::Cpu, VideoCodec::Av1) => (2..=10).rev().map(Preset::SvtAv1).collect(),
        (VideoEncoder::Nvenc, _) => {
            let usual = [
                NvencPreset::P4,
                NvencPreset::P5,
                NvencPreset::P6,
                NvencPreset::P7,
            ];
            usual.map(Preset::Nvenc).to_vec()
        }
        _ => Vec::new(),
    }
}

/// The codecs the codec picker offers on `encoder`. With a `device`, they
/// are the codecs whose trial passed on it. Without one, they are the
/// codecs remuxkit offers on `encoder` on this platform
fn offered_codecs(encoder: VideoEncoder, device: Option<&EncodeDevice>) -> Vec<VideoCodec> {
    match device {
        Some(device) => device.codecs.iter().map(|encoded| encoded.codec).collect(),
        None => (VideoCodec::ALL.into_iter())
            .filter(|&codec| encoder.offers(codec))
            .collect(),
    }
}

/// `crop` with `side` set to `pixels`. A crop that cuts nothing off is
/// `None`
pub(super) fn with_crop_side(
    crop: Option<PictureCrop>,
    side: Side,
    pixels: u16,
) -> Option<PictureCrop> {
    let mut offsets = crop.map_or([0; 4], PictureCrop::offsets);
    offsets[side as usize] = pixels;
    let [left, right, top, bottom] = offsets;

    (offsets != [0; 4]).then_some(PictureCrop {
        left,
        right,
        top,
        bottom,
    })
}

/// Sets the crop of an encode of `source`. A scale the cropped picture
/// fits in is taken back, since the size picker no longer offers it
pub(super) fn set_crop(encode: &mut VideoEncode, crop: Option<PictureCrop>, source: &VideoTrack) {
    encode.crop = crop;
    let (width, height) = cropped_size(source, crop);
    encode.scale = encode.scale.filter(|scale| !scale.fits(width, height));
}

/// The box the two size fields show. It is the scale's, and the cropped
/// picture's own size while nothing is scaled
pub(super) fn size_fields(encode: &VideoEncode, source: &VideoTrack) -> ScaleToFit {
    let (width, height) = cropped_size(source, encode.crop);

    encode.scale.unwrap_or(ScaleToFit { width, height })
}

/// Sets the box that the cropped picture of `source` is scaled down to fit
/// in. A box the picture already fits in scales nothing, so it is no scale
pub(super) fn set_scale(encode: &mut VideoEncode, fit: ScaleToFit, source: &VideoTrack) {
    let (width, height) = cropped_size(source, encode.crop);
    encode.scale = Some(fit).filter(|fit| !fit.fits(width, height));
}

/// The size of `source`'s picture once `crop` is cut off
fn cropped_size(source: &VideoTrack, crop: Option<PictureCrop>) -> (u32, u32) {
    let (width, height) = source.shown_size();

    crop.map_or((width, height), |crop| crop.cropped_size(width, height))
}

/// A size the size picker offers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeChoice {
    /// The cropped picture's own size. `None` for pictures of many sizes
    Own(Option<(u32, u32)>),
    ScaledDown(ScaleToFit),
}

impl SizeChoice {
    /// The choice that stands for `scale`, for cropped pictures of the size
    /// `own`
    fn of(scale: Option<ScaleToFit>, own: Option<(u32, u32)>) -> SizeChoice {
        scale.map_or(SizeChoice::Own(own), SizeChoice::ScaledDown)
    }

    fn scale(self) -> Option<ScaleToFit> {
        match self {
            SizeChoice::Own(_) => None,
            SizeChoice::ScaledDown(scale) => Some(scale),
        }
    }
}

impl std::fmt::Display for SizeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            SizeChoice::Own(Some((width, height))) => write!(f, "{width}×{height}"),
            SizeChoice::Own(None) => f.write_str("own size"),
            SizeChoice::ScaledDown(scale) => {
                let mut named = ScaleToFit::NAMED.iter();
                match named.find(|(_, named)| *named == scale) {
                    Some((name, _)) => f.write_str(name),
                    // the two fields beside the picker show the box
                    None => f.write_str("custom"),
                }
            }
        }
    }
}

/// The sizes the size picker offers for cropped pictures of the sizes
/// `pictures`: their own, then each named size that one of them does not
/// fit in
fn offered_sizes(pictures: &[(u32, u32)]) -> Vec<SizeChoice> {
    let too_large = |scale: &ScaleToFit| {
        let mut pictures = pictures.iter();
        pictures.any(|(width, height)| !scale.fits(*width, *height))
    };
    let smaller = (ScaleToFit::NAMED.iter())
        .map(|(_, scale)| *scale)
        .filter(too_large)
        .map(SizeChoice::ScaledDown);

    std::iter::once(SizeChoice::Own(alike(pictures.iter().copied())))
        .chain(smaller)
        .collect()
}

/// The scale that `encodes` share. A picture that fits in it already is not
/// scaled, and shares it too. `None` where they differ
fn shared_scale(encodes: &[(&VideoTrack, VideoEncode)]) -> Option<Option<ScaleToFit>> {
    let Some(scale) = encodes.iter().find_map(|(_, encode)| encode.scale) else {
        return Some(None);
    };
    let shares = |(source, encode): &(&VideoTrack, VideoEncode)| match encode.scale {
        Some(own) => own == scale,
        None => {
            let (width, height) = cropped_size(source, encode.crop);
            scale.fits(width, height)
        }
    };

    encodes.iter().all(shares).then_some(Some(scale))
}

/// The width or the height that the pictures of `encodes` have to fit in,
/// whichever `side` picks. The other one can differ, so that a width typed
/// for pictures of many heights stays in its field. A picture that is
/// small enough shares it, and pictures that are not scaled share their own
fn shared_side(
    encodes: &[(&VideoTrack, VideoEncode)],
    side: impl Fn(ScaleToFit) -> u32,
) -> Option<u32> {
    let own = |source: &VideoTrack, encode: &VideoEncode| side(size_fields(encode, source));
    let mut scaled = encodes.iter().filter(|(_, encode)| encode.scale.is_some());
    let Some((source, encode)) = scaled.next() else {
        return alike(encodes.iter().map(|(source, encode)| own(source, encode)));
    };
    let limit = own(source, encode);
    let shares = |(source, encode): &(&VideoTrack, VideoEncode)| match encode.scale {
        Some(scale) => side(scale) == limit,
        None => own(source, encode) <= limit,
    };

    encodes.iter().all(shares).then_some(limit)
}

const SWITCH: Id = Id::new("processing.video_encode");
const CODEC: Id = Id::new("processing.video_encode.codec");
const QUALITY: Id = Id::new("processing.video_encode.quality");
const PRESET: Id = Id::new("processing.video_encode.preset");
const PARALLELISM: Id = Id::new("processing.video_encode.parallelism");
const SIMPLE: Id = Id::new("processing.video_encode.simple");
const EXPERT: Id = Id::new("processing.video_encode.expert");
const LINE: Id = Id::new("processing.video_encode.line");
const EDITOR: Id = Id::new("processing.video_encode.editor");
const SAVED: Id = Id::new("processing.video_encode.saved");
const DETECT: Id = Id::new("processing.video_encode.detect");
const LEFT: Id = Id::new("processing.video_encode.left");
const RIGHT: Id = Id::new("processing.video_encode.right");
const TOP: Id = Id::new("processing.video_encode.top");
const BOTTOM: Id = Id::new("processing.video_encode.bottom");
const SIZE: Id = Id::new("processing.video_encode.size");
const WIDTH: Id = Id::new("processing.video_encode.width");
const HEIGHT: Id = Id::new("processing.video_encode.height");

/// A track as probed, and its encode while the section is on for it
pub(super) type Encoded<'a> = (&'a VideoTrack, Option<VideoEncode>);

/// What the tracks are, and what they become while the section is on:
/// `HEVC 3840×2160 → AV1 3840×2160`. The first size is the picture as its
/// container shows it. The second is what the crop and the scale leave of
/// it. Tracks that share only the codec leave the size out, and codecs that
/// differ read as mixed
fn summary(tracks: &[Encoded<'_>]) -> String {
    let named = |pictures: Option<Vec<(&str, (u32, u32))>>| {
        let pictures = pictures.unwrap_or_default();
        let codec = alike(pictures.iter().map(|(codec, _)| *codec));
        let size = alike(pictures.iter().map(|(_, size)| *size));

        match (codec, size) {
            (Some(codec), Some((width, height))) => format!("{codec} {width}×{height}"),
            (Some(codec), None) => codec.to_owned(),
            (None, _) => MIXED.to_owned(),
        }
    };
    let was = (tracks.iter())
        .map(|(source, _)| Some((codec_label(&source.common.codec), source.shown_size())));
    let was = named(was.collect());
    if tracks.iter().all(|(_, encode)| encode.is_none()) {
        return was;
    }
    let becomes = tracks.iter().map(|(source, encode)| {
        let (width, height) = source.shown_size();
        let encode = encode.as_ref()?;
        Some((
            codec_label(encode.codec.probe_name()),
            encode.picture_size(width, height),
        ))
    });

    format!("{was} → {}", named(becomes.collect()))
}

/// Wide enough for a side of four digits
const SIZE_FIELD_WIDTH: f32 = 50.0;

/// The quality field, on `scale`, at the quality `current`. A typed value
/// outside the scale leaves the field as it was. An empty field is the
/// scale's lowest value, and that value shows as an empty field over its
/// dim number. A cleared field then stays empty, and the next digit typed
/// is the value's first. `current` is `None` for tracks whose qualities
/// differ
fn quality_field<'a>(
    focus: &Focus,
    current: Option<u8>,
    scale: &QualityScale,
    on_quality: impl Fn(u8) -> Message + 'a,
) -> Element<'a, Message> {
    let range = scale.range.clone();
    let lowest = *range.start();
    let typed = move |text: String| {
        let quality = match text.is_empty() {
            true => Some(lowest),
            false => text.parse().ok().filter(|quality| range.contains(quality)),
        };

        quality.or(current).map_or(Message::NotTaken, &on_quality)
    };
    let (shown, under) = match current {
        Some(current) if current == lowest => (String::new(), lowest.to_string()),
        Some(current) => (current.to_string(), lowest.to_string()),
        None => (String::new(), MIXED.to_owned()),
    };

    let field = text_input(&under, &shown)
        .on_input(typed)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::field);

    focus.field(FocusArea::Right, QUALITY, field)
}

/// The hint on the quality setting's name. It says which way `scale`
/// keeps more of the picture
fn quality_hint(scale: &QualityScale) -> &'static str {
    match scale.higher_keeps_more {
        true => "Higher means better quality and a larger file",
        false => "Lower means better quality and a larger file",
    }
}

/// The two modes of an encode side by side, for `track`: Simple, with
/// the quality and the preset, and Expert, with the line of parameters.
/// The mode in use is raised. `expert` is `None` for tracks in both modes,
/// and neither is raised. `quality_start` is the number a press hands on
/// (`VideoEdit::Expert`)
fn mode_bar<'a>(
    track: TrackRef,
    expert: Option<bool>,
    quality_start: Option<u8>,
    focus: &Focus,
) -> Element<'a, Message> {
    let mode = |id: Id, name: &'static str, is_expert: bool| {
        let in_use = expert == Some(is_expert);
        let name = text(name)
            .font(theme::font::UI_MEDIUM)
            .width(Fill)
            .align_x(iced::alignment::Horizontal::Center);
        let press = button(name)
            .width(Fill)
            .padding([4, 8])
            .style(theme::button::segment(in_use))
            .on_press(Message::VideoEdit(
                track,
                VideoEdit::Expert(is_expert, quality_start),
            ));

        focus.control(FocusArea::Right, id, press)
    };
    let simple = mode(SIMPLE, "Simple", false);
    let expert = mode(EXPERT, "Expert", true);

    container(row![simple, expert].spacing(2))
        .padding(2)
        .width(Fill)
        .style(theme::container::segments)
        .into()
}

/// The field of an encode's line of parameters under its name, and the
/// strips that go under it. The field is red while a job
/// cannot run with its text. Where the text does not read, or the
/// encoder's table has something against it, the reasons show in a box
/// under the field while the pointer rests on it, and while the keys have
/// the focus on it. Where the encoder refused the line in the trial, a
/// danger strip says so, with the encoder's reasons. The field takes the
/// warning colour while the encoder took the line with something to say of
/// it, and a warning strip holds each thing said. A spinner stands beside
/// the name while the
/// encoder is open with the line. It does not show while the trial waits
/// for the typing to end. The keys reach the field as the stop `stop`.
/// `beside_name` stands at the end of the name's row
pub(crate) fn line_view<'a, Message: Clone + 'a>(
    line: ShownLine<'a>,
    stop: (FocusArea, Id),
    focus: &Focus,
    on_action: impl Fn(text_editor::Action) -> Message + 'a,
    beside_name: Option<Element<'a, Message>>,
) -> (Element<'a, Message>, Vec<Element<'a, Message>>) {
    let ShownLine { field, standing } = line;
    let (area, id) = stop;
    let editor = text_editor(&field.content)
        .placeholder(if field.differs { MIXED } else { "" })
        .on_action(on_action)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .wrapping(Wrapping::WordOrGlyph)
        .padding([4, 6])
        .height(Shrink)
        .style(theme::text_editor::line(&standing));
    let problems: &[String] = match &standing {
        LineStanding::Refused(problems) => problems,
        _ => &[],
    };
    let pinned = focus.rings(&id);
    let field = focus.editor(area, id, editor);
    let field = widgets::problems_under(field, problems, pinned);
    let name = super::control_name("Parameters");
    let trying = matches!(standing, LineStanding::Trying).then(|| widgets::spinner(10.0, true));
    let name = row![name].extend(trying).spacing(6).align_y(Center);
    let name = row![container(name).width(Fill)]
        .extend(beside_name)
        .align_y(Center);
    let strips = match standing {
        LineStanding::RefusedByEncoder(refusal) => vec![widgets::strip(refusal, Tone::Danger)],
        LineStanding::Noted(notes) => {
            let strip = |note| widgets::strip(note, Tone::Warning);

            notes.into_iter().map(strip).collect()
        }
        _ => Vec::new(),
    };

    (column![name, field].spacing(4).into(), strips)
}

/// The value that `of` gives of every one of `encodes`. `None` where they
/// differ
fn shared<T: PartialEq>(
    encodes: &[(&VideoTrack, VideoEncode)],
    of: impl Fn(&VideoEncode) -> T,
) -> Option<T> {
    alike(encodes.iter().map(|(_, encode)| of(encode)))
}

/// The picture of a track that is encoded, as its crop is shown
pub(super) struct Cropped<'a> {
    pub source: &'a VideoTrack,
    pub crop: Option<PictureCrop>,
    pub detection: Option<&'a CropDetection>,
    /// The name of its file
    pub file: String,
}

/// The crop's fields and the button that detects it, as lines of the body.
/// Pictures of several sizes have fields for each size, since a crop typed
/// for one cuts another wrong. A detection gives each picture its own crop
pub(super) fn crop_controls<'a>(
    track: TrackRef,
    pictures: &[Cropped<'_>],
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let mut sizes: Vec<((u32, u32), Vec<&Cropped<'_>>)> = Vec::new();
    for picture in pictures {
        let size = picture.source.shown_size();
        match sizes.iter_mut().find(|(of, _)| *of == size) {
            Some((_, alike)) => alike.push(picture),
            None => sizes.push((size, vec![picture])),
        }
    }

    let several = sizes.len() > 1;
    let sides = sizes.into_iter().enumerate().map(|(at, (size, alike))| {
        let (width, height) = size;
        let name = several.then(|| {
            let count = plural(alike.len(), "track");
            fact(format!("{width}×{height} · {count}"))
        });

        let of_size = several.then_some(size);
        let fields = column(name).push(crop_fields(track, &alike, of_size, at, focus));
        fields.spacing(4).into()
    });
    let hint = Some("Cuts pixels off each side, even numbers only");
    let detection = super::labelled("Crop", hint, crop_detection(focus, track, pictures));
    let failures = (pictures.iter())
        .filter_map(|of| Some((of.detection?.failure()?, of.file.as_str())))
        .collect();
    let failures = (said_of(failures, pictures.len()).into_iter())
        .map(|reason| widgets::strip(reason, Tone::Danger));

    std::iter::once(detection)
        .chain(sides)
        .chain(failures)
        .collect()
}

/// The four fields of the crop of `pictures`, which are the `at`th set of
/// fields. `of_size` is their size where others have another
fn crop_fields<'a>(
    track: TrackRef,
    pictures: &[&Cropped<'_>],
    of_size: Option<(u32, u32)>,
    at: usize,
    focus: &Focus,
) -> Element<'a, Message> {
    let fields = [
        (Side::Left, LEFT, "L", "Left"),
        (Side::Right, RIGHT, "R", "Right"),
        (Side::Top, TOP, "T", "Top"),
        (Side::Bottom, BOTTOM, "B", "Bottom"),
    ];
    let fields = fields.into_iter().map(|(side, id, label, hint)| {
        let offset = |of: &&Cropped<'_>| {
            let offsets = of.crop.map_or([0; 4], PictureCrop::offsets);
            offsets[side as usize]
        };
        // the first set has the ids that the one of a single file has
        let id = match at {
            0 => id,
            _ => Id::from(format!("processing.video_encode.crop.{at}.{label}")),
        };
        let on = move |pixels| {
            let edit = match of_size {
                Some(size) => VideoEdit::CropSideOf(size, side, pixels),
                None => VideoEdit::CropSide(side, pixels),
            };
            Message::VideoEdit(track, edit)
        };

        number(
            focus,
            id,
            label,
            hint,
            alike(pictures.iter().map(offset)),
            on,
        )
    });

    row(fields).spacing(8).into()
}

/// The button that detects the crops, and how the detections stand
fn crop_detection<'a>(
    focus: &Focus,
    track: TrackRef,
    pictures: &[Cropped<'_>],
) -> Element<'a, Message> {
    let detections = || pictures.iter().filter_map(|picture| picture.detection);
    let awaited = detections().filter(|of| of.is_awaited()).count();
    let without_bars = detections().filter(|of| matches!(of, CropDetection::NoBars));
    let without_bars = without_bars.count();
    let detect = widgets::small_button("Detect")
        .on_press_maybe((awaited == 0).then_some(Message::DetectCrop(track)))
        .style(theme::button::secondary);
    let detect = widgets::hinted(detect, "Finds the black bars");
    let detect = focus.control_if(awaited == 0, FocusArea::Right, DETECT, detect);
    let left = detections().filter(|of| of.is_reading()).count();
    let spinner = (awaited > 0).then(|| widgets::spinner(10.0, true));
    let state = match (awaited, without_bars) {
        (0, 0) => None,
        (0, none) if none == pictures.len() => Some("none".to_owned()),
        (0, none) => Some(format!("none in {none}")),
        _ if pictures.len() == 1 || left == 0 => None,
        _ => Some(format!("{left} left")),
    };
    let line = row![detect].extend(spinner).extend(state.map(fact));

    line.spacing(6).align_y(Center).into()
}

/// The encode section of a video track: its switch, then the codec, the
/// bar of its two modes, the quality, the preset, SVT-AV1's parallelism,
/// the crop and the size. In expert mode the field of the line of
/// parameters and the picker of the encoder's saved sets, both of
/// `expert`, take the place of the quality, the preset and the
/// parallelism. A pick of a set becomes the line.
/// `device` is the GPU and the encoder a job encodes on. The quality field
/// is on the device's scale. The codec picker lists the device's codecs.
/// Each codec the device refuses is in the list too, greyed out, with the
/// reason beside it. Without a `device`, the scale and the codecs come
/// from the encoder. `crop` are the controls of the crop
/// (`crop_controls`).
///
/// `tracks` are those that the section edits: `track` alone, or those of
/// many files. The switch is on while it is on for every one of them. A
/// value that they do not share reads as mixed. What depends on the encoder
/// and the codec waits until they share both
pub(super) fn view<'a>(
    track: TrackRef,
    tracks: &[Encoded<'_>],
    device: Option<&EncodeDevice>,
    crop: Vec<Element<'a, Message>>,
    expert: Option<ExpertFacts<'a, '_>>,
    focus: &Focus,
) -> Element<'a, Message> {
    let encodes: Option<Vec<(&VideoTrack, VideoEncode)>> = (tracks.iter())
        .map(|(source, encode)| Some((*source, encode.clone()?)))
        .collect();
    let encodes = encodes.filter(|encodes| !encodes.is_empty());
    let edit = move |edit| Message::VideoEdit(track, edit);
    let header = super::header(
        focus,
        SWITCH,
        "Encode",
        encodes.is_some(),
        move |on| edit(VideoEdit::Encode(on)),
        summary(tracks),
        None,
    );
    let Some(encodes) = encodes else {
        return super::section(header, false);
    };

    // a codec the device refuses is listed too, greyed out. So is a codec
    // or a preset set outside its picker, so the picker shows it
    let encoder = shared(&encodes, |encode| encode.encoder);
    let set_codec = shared(&encodes, |encode| encode.codec);
    let encodes_by = encoder.zip(set_codec);
    let refused_codecs = device.map_or_else(Vec::new, |device| device.refused_codecs.clone());
    let mut codecs = match encoder {
        Some(encoder) => offered_codecs(encoder, device),
        None => {
            let encoders = encodes.iter().map(|(_, encode)| encode.encoder);
            offered_to_all(encoders.map(|encoder| offered_codecs(encoder, None)))
        }
    };
    let unlisted = (refused_codecs.iter().map(|refusal| refusal.codec)).chain(set_codec);
    for codec in unlisted {
        if !codecs.contains(&codec) {
            codecs.push(codec);
        }
    }

    // a picked codec starts at its start on the device's scale. The picker
    // outlives `device`, so it holds the device's entry
    let entry = device.map(EncodeOnPick::of);
    let start_here =
        (entry.as_ref().zip(set_codec)).and_then(|(entry, codec)| entry.quality_start(codec));
    let codec = super::picker(focus, CODEC, codecs, set_codec, move |codec| {
        let start = entry.as_ref().and_then(|entry| entry.quality_start(codec));
        edit(VideoEdit::Codec(codec, start))
    })
    .placeholder(MIXED)
    .refused(move |codec| {
        let refusal = refused_codecs
            .iter()
            .find(|refusal| refusal.codec == *codec);

        refusal.map(|refusal| refusal.reason.clone())
    });
    let in_expert = shared(&encodes, |encode| {
        matches!(encode.settings, EncoderSettings::Expert { .. })
    });
    let modes = mode_bar(track, in_expert, start_here, focus);
    let simple = encodes_by.filter(|_| in_expert == Some(false));
    let expert = expert.filter(|_| in_expert == Some(true));
    let saved = expert.as_ref().map(|expert| {
        let stop = (FocusArea::Right, SAVED);
        let take = move |set| Message::TakeSet(track, set);
        let picker = saved_picker(expert.line.field, expert.saved_sets, stop, focus, take);

        super::labelled("Saved", None, picker)
    });
    let line = expert.map(|expert| {
        let editor = expert.has_page.then(|| {
            let editor = widgets::glyph_button(theme::icon::SLIDERS)
                .on_press(Message::OpenParameterEditor(track));

            focus.control(FocusArea::Right, EDITOR, editor)
        });

        line_view(
            expert.line,
            (FocusArea::Right, LINE),
            focus,
            move |action| Message::EncoderLine(track, action),
            editor,
        )
    });
    // the strips come and go while a size is typed. They are in one place
    // with the line, so that the fields below keep theirs and the typing
    let line = line.map(|(line, strips)| column![line].extend(strips).spacing(8).into());
    let quality = simple.map(|(encoder, codec)| {
        // a codec the device does not encode keeps the encoder's own scale.
        // VA-API's HEVC on an Intel GPU takes Quick Sync's ICQ
        let device_scale = device.and_then(|device| device.quality_scale(codec));
        let scale = (device_scale.cloned()).unwrap_or(encoder.quality_scale(codec));
        let current = shared(&encodes, |encode| encode.settings.quality()).flatten();
        let on_quality = move |quality| edit(VideoEdit::Quality(quality));
        let field = quality_field(focus, current, &scale, on_quality);

        super::labelled(scale.word, Some(quality_hint(&scale)), field)
    });
    let preset = simple.and_then(|(encoder, codec)| {
        let chosen = shared(&encodes, |encode| encode.settings.preset()).flatten();
        let mut presets = offered_presets(encoder, codec);
        presets.extend(chosen.filter(|preset| !presets.contains(preset)));
        if presets.is_empty() {
            return None;
        }

        let picker = super::picker(focus, PRESET, presets, chosen, move |preset| {
            edit(VideoEdit::Preset(preset))
        })
        .placeholder(MIXED);
        let hint = "Fastest first, best quality last";

        Some(super::labelled("Preset", Some(hint), picker))
    });
    let parallelism = simple.filter(|(encoder, codec)| encoder.takes_parallelism(*codec));
    let parallelism = parallelism.map(|_| {
        let chosen = shared(&encodes, |encode| encode.settings.parallelism());
        let chosen = chosen.map(ParallelismChoice);
        let on_pick = move |ParallelismChoice(level)| edit(VideoEdit::Parallelism(level));
        let picker = super::picker(focus, PARALLELISM, offered_parallelism(), chosen, on_pick)
            .placeholder(MIXED);
        let hint = "Lower takes less memory but encodes slower";

        super::labelled("Parallelism", Some(hint), picker)
    });

    let pictures = encodes
        .iter()
        .map(|(source, encode)| cropped_size(source, encode.crop));
    let pictures: Vec<(u32, u32)> = pictures.collect();
    let scale = shared_scale(&encodes);
    let size = super::picker(
        focus,
        SIZE,
        offered_sizes(&pictures),
        scale.map(|scale| SizeChoice::of(scale, alike(pictures.iter().copied()))),
        move |size: SizeChoice| edit(VideoEdit::Scale(size.scale())),
    )
    .placeholder(MIXED);
    let shown = |pixels: u32| u16::try_from(pixels).unwrap_or(u16::MAX);
    let width = shared_side(&encodes, |fit| fit.width).map(shown);
    let height = shared_side(&encodes, |fit| fit.height).map(shown);
    let fit_width = number_input(width, super::MIXED, move |width| {
        edit(VideoEdit::ScaleWidth(width))
    });
    let fit_height = number_input(height, super::MIXED, move |height| {
        edit(VideoEdit::ScaleHeight(height))
    });
    let fit_width = fit_width.width(SIZE_FIELD_WIDTH);
    let fit_height = fit_height.width(SIZE_FIELD_WIDTH);
    let fit_line = row![
        focus.field(FocusArea::Right, WIDTH, fit_width),
        text("×").size(theme::text::SMALL).style(theme::text::dim),
        focus.field(FocusArea::Right, HEIGHT, fit_height),
    ]
    .spacing(6)
    .align_y(Center);

    let size_hint = Some("Scales down to fit, keeps the aspect ratio");
    let body = column![header, super::labelled("Codec", None, codec)]
        .push(modes)
        .extend(quality)
        .extend(preset)
        .extend(parallelism)
        .extend(line)
        .extend(saved)
        .extend(crop)
        .push(super::labelled("Size", size_hint, size))
        .push(super::indented(fit_line))
        .spacing(8);

    super::section(body, true)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::spec::FelUse;
    use remuxkit_core::testing::hdr10;
    use remuxkit_core::tools::DeviceCodec;

    use super::*;

    /// A probed 3840 by 2160 HEVC track
    fn source() -> VideoTrack {
        let Track::Video(mut video) = hdr10(0) else {
            unreachable!()
        };
        (video.width, video.height) = (3840, 2160);

        *video
    }

    /// A probed 1920 by 1080 HEVC track
    fn full_hd_source() -> VideoTrack {
        VideoTrack {
            width: 1920,
            height: 1080,
            ..source()
        }
    }

    fn full_hd() -> ScaleToFit {
        ScaleToFit {
            width: 1920,
            height: 1080,
        }
    }

    /// The crop that cuts `rows` off the top and off the bottom
    fn letterbox(rows: u16) -> Option<PictureCrop> {
        Some(PictureCrop {
            left: 0,
            right: 0,
            top: rows,
            bottom: rows,
        })
    }

    /// The `Encode on` entry of `encoder` on a GPU that encodes `codecs`,
    /// each from its start
    fn on_gpu(encoder: VideoEncoder, codecs: &[(VideoCodec, u8)]) -> EncodeOnPick {
        EncodeOnPick {
            encoder,
            gpu: Some("GPU".to_owned()),
            codecs: codecs.to_vec(),
        }
    }

    #[test]
    fn the_switch_starts_at_hevc_and_a_codec_at_its_own_quality_and_preset() {
        let on = starting_encode(&EncodeOnPick::CPU);
        let slow = Preset::X265(X265Preset::Slow);
        let hevc = (VideoCodec::Hevc, EncoderSettings::simple(18, Some(slow)));
        assert_eq!((on.codec, on.settings.clone()), hevc);

        let av1 = restart_at_codec(&on, VideoCodec::Av1, None);
        let preset_4 = Some(Preset::SvtAv1(4));
        assert_eq!(
            (av1.codec, av1.settings.clone()),
            (VideoCodec::Av1, EncoderSettings::simple(25, preset_4))
        );
        assert_eq!(restart_at_codec(&av1, VideoCodec::Hevc, None), on);
    }

    #[test]
    fn the_parallelism_picker_offers_auto_then_each_level() {
        let labels: Vec<String> = (offered_parallelism().iter())
            .map(ToString::to_string)
            .collect();
        assert_eq!(labels, ["auto", "1", "2", "3", "4", "5", "6"]);
    }

    #[test]
    fn svt_av1_starts_at_its_own_parallelism_and_goes_back_to_it_on_a_new_codec_or_encoder() {
        let av1 = restart_at_codec(&starting_encode(&EncodeOnPick::CPU), VideoCodec::Av1, None);
        let level = |encode: &VideoEncode| encode.settings.parallelism();
        assert_eq!(level(&av1), None, "SVT-AV1 picks its own");
        let mut level_3 = av1;
        level_3.settings.set_parallelism(Some(3));
        let hevc = restart_at_codec(&level_3, VideoCodec::Hevc, None);
        assert_eq!(level(&hevc), None);
        let arc = on_gpu(
            VideoEncoder::Qsv,
            &[(VideoCodec::Hevc, 21), (VideoCodec::Av1, 16)],
        );
        assert_eq!(level(&restart_at_encoder(&level_3, &arc)), None);
    }

    #[test]
    fn a_picked_encoder_starts_at_its_own_quality_and_preset_and_keeps_the_picture() {
        let cropped = VideoEncode {
            crop: letterbox(276),
            fel: Some(FelUse::Composed),
            ..starting_encode(&EncodeOnPick::CPU)
        };
        // each GPU starts away from its encoder's own start, which a pick
        // must not fall back to
        let ampere = on_gpu(VideoEncoder::Nvenc, &[(VideoCodec::Hevc, 24)]);
        let nvenc = restart_at_encoder(&cropped, &ampere);
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));
        assert_eq!(
            (nvenc.encoder, nvenc.settings),
            (VideoEncoder::Nvenc, EncoderSettings::simple(24, p7))
        );
        assert_eq!((nvenc.crop, nvenc.fel), (cropped.crop, cropped.fel));

        // a GPU that encodes HEVC alone takes an AV1 encode back to HEVC.
        // NVENC encodes AV1 on some GPUs and not on others
        let av1 = restart_at_codec(&cropped, VideoCodec::Av1, None);
        let vulkan_gpu = on_gpu(VideoEncoder::Vulkan, &[(VideoCodec::Hevc, 15)]);
        let vulkan = restart_at_encoder(&av1, &vulkan_gpu);
        assert_eq!(
            (vulkan.codec, vulkan.settings),
            (VideoCodec::Hevc, EncoderSettings::simple(15, None))
        );
        assert_eq!(vulkan.crop, cropped.crop);
        let nvenc_av1 = VideoEncode {
            encoder: VideoEncoder::Nvenc,
            ..av1.clone()
        };
        let on_ampere = restart_at_encoder(&nvenc_av1, &ampere);
        let quality = |encode: &VideoEncode| encode.settings.quality();
        assert_eq!(
            (on_ampere.codec, quality(&on_ampere)),
            (VideoCodec::Hevc, Some(24))
        );

        // a GPU that encodes AV1 keeps it, at the GPU's start of AV1
        let arc = on_gpu(
            VideoEncoder::Qsv,
            &[(VideoCodec::Hevc, 21), (VideoCodec::Av1, 16)],
        );
        let qsv = restart_at_encoder(&av1, &arc);
        assert_eq!(
            (qsv.codec, qsv.settings),
            (VideoCodec::Av1, EncoderSettings::simple(16, None))
        );
    }

    #[test]
    fn the_pick_s_quality_start_comes_before_the_encoder_s() {
        // VA-API on an Intel GPU starts HEVC on Quick Sync's scale
        let intel = on_gpu(VideoEncoder::Vaapi, &[(VideoCodec::Hevc, 14)]);
        let quality = |encode: VideoEncode| encode.settings.quality();
        assert_eq!(quality(starting_encode(&intel)), Some(14));
        let restarted = restart_at_encoder(&starting_encode(&EncodeOnPick::CPU), &intel);
        assert_eq!(quality(restarted.clone()), Some(14));

        // so does the start a codec pick carries. Without one, the codec
        // goes back to the encoder's start, not to the quality it had
        let mut av1 = restart_at_codec(&restarted, VideoCodec::Av1, None);
        av1.settings.set_quality(30);
        let hevc = |start| quality(restart_at_codec(&av1, VideoCodec::Hevc, start));
        assert_eq!(hevc(Some(14)), Some(14));
        assert_eq!(hevc(None), Some(17));
    }

    #[test]
    fn the_preset_picker_offers_the_encoders_usual_presets_the_fastest_first() {
        let shown = |encoder, codec| {
            let presets = offered_presets(encoder, codec);
            presets.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(
            shown(VideoEncoder::Cpu, VideoCodec::Hevc),
            ["fast", "medium", "slow", "slower", "veryslow"]
        );
        assert_eq!(
            shown(VideoEncoder::Cpu, VideoCodec::Av1),
            ["10", "9", "8", "7", "6", "5", "4", "3", "2"]
        );
        assert_eq!(
            shown(VideoEncoder::Nvenc, VideoCodec::Hevc),
            ["p4", "p5", "p6", "p7"]
        );
        assert!(shown(VideoEncoder::Vulkan, VideoCodec::Hevc).is_empty());
    }

    #[test]
    fn the_codec_picker_offers_the_codecs_of_the_gpus_entry() {
        assert_eq!(
            offered_codecs(VideoEncoder::Cpu, None),
            [VideoCodec::Hevc, VideoCodec::Av1]
        );
        assert_eq!(offered_codecs(VideoEncoder::Amf, None), [VideoCodec::Hevc]);
        // Quick Sync's AV1 is offered on Windows alone
        let qsv_av1 = offered_codecs(VideoEncoder::Qsv, None).contains(&VideoCodec::Av1);
        assert_eq!(qsv_av1, cfg!(windows));
        // a GPU whose trial of AV1 passed
        let on_qsv = |codec| DeviceCodec::own(VideoEncoder::Qsv, codec);
        let device = EncodeDevice {
            gpu: Some("GPU".to_owned()),
            encoder: VideoEncoder::Qsv,
            codecs: vec![on_qsv(VideoCodec::Hevc), on_qsv(VideoCodec::Av1)],
            refused_codecs: Vec::new(),
            encodes_by_default: true,
        };
        assert_eq!(
            offered_codecs(VideoEncoder::Qsv, Some(&device)),
            [VideoCodec::Hevc, VideoCodec::Av1]
        );
    }

    #[test]
    fn the_summary_names_the_picture_the_track_has_and_becomes() {
        let source = source();
        assert_eq!(summary(&[(&source, None)]), "HEVC 3840×2160");
        let cpu = starting_encode(&EncodeOnPick::CPU);
        let av1 = restart_at_codec(&cpu, VideoCodec::Av1, None);
        assert_eq!(
            summary(&[(&source, Some(av1.clone()))]),
            "HEVC 3840×2160 → AV1 3840×2160"
        );

        let cropped_and_scaled = VideoEncode {
            crop: letterbox(276),
            scale: Some(full_hd()),
            ..starting_encode(&EncodeOnPick::CPU)
        };
        assert_eq!(
            summary(&[(&source, Some(cropped_and_scaled))]),
            "HEVC 3840×2160 → HEVC 1920×804"
        );

        // of many tracks, sizes that differ are left out
        let smaller = full_hd_source();
        let scaled = VideoEncode {
            scale: Some(full_hd()),
            ..av1.clone()
        };
        assert_eq!(
            summary(&[(&source, Some(scaled)), (&smaller, Some(av1))]),
            "HEVC → AV1 1920×1080"
        );
    }

    #[test]
    fn a_typed_side_sets_the_crop_and_a_crop_of_nothing_is_none() {
        let top = with_crop_side(None, Side::Top, 276);
        let both = with_crop_side(top, Side::Bottom, 276);
        assert_eq!(both, letterbox(276));

        let bottom = with_crop_side(both, Side::Top, 0);
        assert_eq!(bottom.map(PictureCrop::offsets), Some([0, 0, 0, 276]));
        assert_eq!(with_crop_side(bottom, Side::Bottom, 0), None);
    }

    #[test]
    fn the_size_picker_offers_the_pictures_own_size_then_each_smaller_named_size() {
        let shown = |width, height| {
            let sizes = offered_sizes(&[(width, height)]);
            sizes.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(shown(3840, 1608), ["3840×1608", "1080p", "720p"]);
        assert_eq!(shown(1920, 1080), ["1920×1080", "720p"]);
        assert_eq!(shown(1280, 536), ["1280×536"]);
        // an upright picture is taller than both sizes
        assert_eq!(shown(1080, 1920), ["1080×1920", "1080p", "720p"]);

        // of many pictures, a size is offered when it makes one smaller
        let sizes = offered_sizes(&[(1920, 1080), (3840, 2160)]);
        let sizes: Vec<String> = sizes.iter().map(ToString::to_string).collect();
        assert_eq!(sizes, ["own size", "1080p", "720p"]);
    }

    #[test]
    fn a_picture_that_fits_in_the_scale_of_the_others_shares_it() {
        let (large, small) = (source(), full_hd_source());
        let own = starting_encode(&EncodeOnPick::CPU);
        let scaled = VideoEncode {
            scale: Some(full_hd()),
            ..own.clone()
        };
        let of = |large_encode: &VideoEncode| {
            shared_scale(&[(&large, large_encode.clone()), (&small, own.clone())])
        };
        assert_eq!(of(&own), Some(None));
        assert_eq!(of(&scaled), Some(Some(full_hd())));
        // a second large picture without the scale differs
        assert_eq!(
            shared_scale(&[(&large, scaled), (&large, own.clone())]),
            None
        );
    }

    #[test]
    fn the_size_picker_shows_the_scale_that_is_set() {
        let picture = Some((3840, 1608));
        let own = SizeChoice::of(None, picture);
        assert_eq!((own.to_string().as_str(), own.scale()), ("3840×1608", None));

        let scaled = SizeChoice::of(Some(full_hd()), picture);
        assert_eq!(
            (scaled.to_string().as_str(), scaled.scale()),
            ("1080p", Some(full_hd()))
        );

        let unnamed = ScaleToFit {
            width: 2560,
            height: 1440,
        };
        assert_eq!(SizeChoice::ScaledDown(unnamed).to_string(), "custom");
    }

    #[test]
    fn the_size_fields_show_the_box_and_a_box_the_picture_fits_in_scales_nothing() {
        let mut encode = starting_encode(&EncodeOnPick::CPU);
        let own = ScaleToFit {
            width: 3840,
            height: 2160,
        };
        assert_eq!(size_fields(&encode, &source()), own);

        let narrower = ScaleToFit { width: 2560, ..own };
        set_scale(&mut encode, narrower, &source());
        assert_eq!(size_fields(&encode, &source()), narrower);
        assert_eq!(encode.picture_size(3840, 2160), (2560, 1440));

        set_scale(&mut encode, own, &source());
        assert_eq!(encode.scale, None);
    }

    #[test]
    fn a_crop_takes_back_a_scale_the_cropped_picture_fits_in() {
        let mut encode = VideoEncode {
            scale: Some(full_hd()),
            ..starting_encode(&EncodeOnPick::CPU)
        };
        set_crop(&mut encode, letterbox(276), &source());
        assert_eq!(
            (encode.crop, encode.scale),
            (letterbox(276), Some(full_hd()))
        );

        // 1920 by 1080 is left of the picture
        let quarter = PictureCrop {
            left: 960,
            right: 960,
            top: 540,
            bottom: 540,
        };
        set_crop(&mut encode, Some(quarter), &source());
        assert_eq!((encode.crop, encode.scale), (Some(quarter), None));
    }

    /// Digits go into the field one by one, and each is an edit of its own
    #[test]
    fn a_width_that_is_typed_stays_in_its_field() {
        let small = VideoTrack {
            width: 854,
            height: 480,
            ..source()
        };
        let sources = [source(), full_hd_source(), small];
        let start = starting_encode(&EncodeOnPick::CPU);
        let mut encodes = sources.each_ref().map(|source| (source, start.clone()));
        let width = |encodes: &[_]| shared_side(encodes, |fit| fit.width);
        let height = |encodes: &[_]| shared_side(encodes, |fit| fit.height);
        assert_eq!((width(&encodes), height(&encodes)), (None, None));

        for typed in [1, 12, 128, 1280] {
            for (source, encode) in &mut encodes {
                let fit = ScaleToFit {
                    width: typed,
                    ..size_fields(encode, source)
                };
                set_scale(encode, fit, source);
            }
            assert_eq!(width(&encodes), Some(typed));
        }
        assert_eq!(height(&encodes), None, "each has the height it had");
        assert_eq!(encodes[2].1.scale, None, "it is narrower already");
    }
}
