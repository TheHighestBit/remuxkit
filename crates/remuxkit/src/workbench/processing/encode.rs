use iced::widget::{Id, column};
use remuxkit_core::probe::AudioTrack;
use remuxkit_core::spec::{
    AudioCodec, AudioEncode, AudioIntents, Downmix, Intents, Takes, TrackRef, exceeds_flac,
    kbps_label,
};

use crate::focus::{Area as FocusArea, Focus};
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::Message;
use crate::workbench::labels::{audio_format, channels_label, layout, short_layout};

/// One control of the encode section
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEdit {
    /// The encode switch
    Encode(bool),
    Codec(AudioCodec),
    /// The rate picker, in kbps
    Bitrate(u32),
    /// The channels picker. `None` keeps the track's channels, or the most
    /// the encoder writes
    Downmix(Option<Downmix>),
}

/// The track's intents with `edit` applied to `current`. `source` is the
/// track as probed. A control of a section that is off changes nothing.
/// The section draws no controls while it is off
pub(in crate::workbench) fn audio_edited(
    current: Option<&Intents>,
    source: &AudioTrack,
    edit: AudioEdit,
) -> Intents {
    let mut audio = match current {
        Some(Intents::Audio(audio)) => *audio,
        _ => AudioIntents::default(),
    };
    audio.encode = match (edit, audio.encode) {
        (AudioEdit::Encode(on), _) => on.then(|| starting_encode(source)),
        (_, None) => None,
        (AudioEdit::Codec(codec), Some(encode)) => Some(match_encode_to_pickers(
            AudioEncode { codec, ..encode },
            source,
        )),
        (AudioEdit::Bitrate(kbps), Some(encode)) => Some(AudioEncode {
            bitrate_kbps: Some(kbps),
            ..encode
        }),
        (AudioEdit::Downmix(downmix), Some(encode)) => Some(match_encode_to_pickers(
            AudioEncode { downmix, ..encode },
            source,
        )),
    };

    Intents::Audio(audio)
}

/// The encode the switch starts `source` at. A lossless track starts at
/// FLAC. FLAC keeps every sample. A track with samples FLAC cannot hold
/// starts at AC-3.
fn starting_encode(source: &AudioTrack) -> AudioEncode {
    let codec = match source.is_lossless() && !exceeds_flac(source) {
        true => AudioCodec::Flac,
        false => AudioCodec::Ac3,
    };

    encode_at_highest_rate(codec, source)
}

/// The encode a track derived from `source` starts at. It is AC-3 at the
/// highest rate the rate picker offers. Most players play AC-3. The usual
/// derived track is an AC-3 copy of a lossless track
pub(in crate::workbench) fn starting_derived_encode(source: &AudioTrack) -> AudioEncode {
    encode_at_highest_rate(AudioCodec::Ac3, source)
}

/// The encode of `source` to `codec` without a downmix, at the highest
/// rate the rate picker offers
fn encode_at_highest_rate(codec: AudioCodec, source: &AudioTrack) -> AudioEncode {
    let encode = AudioEncode {
        codec,
        bitrate_kbps: None,
        downmix: None,
    };

    match_encode_to_pickers(encode, source)
}

/// `encode` with a downmix and a rate that its pickers offer for
/// `source`. A downmix the pickers do not offer is dropped. A rate they do
/// not offer becomes the highest they do. A lossless codec takes no rate
fn match_encode_to_pickers(mut encode: AudioEncode, source: &AudioTrack) -> AudioEncode {
    let layout = source.channel_layout.as_deref();
    if !downmixes(encode.codec, source.channels, layout).contains(&encode.downmix) {
        encode.downmix = None;
    }

    let rates = rate_presets(encode, source);
    let kept = encode.bitrate_kbps.filter(|kbps| rates.contains(kbps));
    encode.bitrate_kbps = kept.or(rates.last().copied());

    encode
}

/// The channels picker's entries for an encode to `codec` of a track with
/// `channels` channels in `layout`, widest first. The first entry is no
/// downmix. It keeps the track's channels, or the most the encoder writes.
/// Each downmix to fewer channels follows. A layout the encoder refuses
/// also gets the downmix to as many channels
fn downmixes(
    codec: AudioCodec,
    channels: Option<u32>,
    layout: Option<&str>,
) -> Vec<Option<Downmix>> {
    let kept = channels.map(|channels| channels.min(codec.max_channels()));
    let refused = layout.is_some_and(|layout| codec.takes(layout) == Takes::Refused);
    let fewer = Downmix::ALL.into_iter().filter(|mix| {
        kept.is_none_or(|kept| mix.channels() < kept)
            || (refused && Some(mix.channels()) == channels)
    });

    std::iter::once(None).chain(fewer.rev().map(Some)).collect()
}

/// The rates the rate picker offers for `encode` of `source`, in kbps and
/// rising. A lossless codec has none. The spec takes any rate the encoder
/// writes at, and the picker offers the usual few
fn rate_presets(encode: AudioEncode, source: &AudioTrack) -> Vec<u32> {
    let codec = encode.codec;
    // a track of unknown channels may have as many as the encoder writes
    let channels = encode.encoded_channels(source.channels);
    let channels = channels.unwrap_or(codec.max_channels());
    let surround = channels > 2;
    let presets = match codec {
        AudioCodec::Flac => Vec::new(),
        AudioCodec::Ac3 if surround => vec![448, 640],
        AudioCodec::Eac3 if surround => vec![640, 768, 1024],
        AudioCodec::Ac3 | AudioCodec::Eac3 => vec![192, 256],
        AudioCodec::Opus if surround => vec![48 * channels, 64 * channels],
        AudioCodec::Opus => vec![96, 128],
        // the LFE of 5.1 takes next to nothing
        AudioCodec::Aac => vec![96 * channels.min(5), 128 * channels.min(5)],
    };

    // a track of unknown sample rate is taken at 48 kHz
    let Some(written) = codec.rates(channels, source.sample_rate.unwrap_or(48_000)) else {
        return Vec::new();
    };

    presets
        .into_iter()
        .filter(|kbps| written.contains(*kbps))
        .collect()
}

/// The hint of the audio codec picker's choice `codec`
fn codec_hint(codec: &AudioCodec) -> &'static str {
    match codec {
        AudioCodec::Flac => "keeps every sample · makes the largest track",
        AudioCodec::Opus => "makes the smallest track for the same sound · fewer players play it",
        AudioCodec::Aac => {
            "plays on most devices · smaller than AC-3 for the same sound · 5.1 at most"
        }
        AudioCodec::Eac3 => "plays on most devices · goes above AC-3's 640 kbps · 5.1 at most",
        AudioCodec::Ac3 => "plays on nearly every device · 5.1 at most",
    }
}

/// A rate as the rate picker shows it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kbps(u32);

impl std::fmt::Display for Kbps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&kbps_label(self.0))
    }
}

/// One entry of the channels picker
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Channels {
    downmix: Option<Downmix>,
    /// The channels the encode comes out with. `None` for a track whose
    /// channels the probe does not know
    encoded: Option<u32>,
}

/// `5.1`, or `as source` for the channels of a track the probe did not
/// count
impl std::fmt::Display for Channels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.encoded {
            Some(channels) => f.write_str(&channels_label(channels)),
            None => f.write_str("as source"),
        }
    }
}

/// What the track is, and what it becomes while the section is on:
/// `TrueHD 7.1 → AC-3 5.1`
fn summary(source: &AudioTrack, encode: Option<AudioEncode>) -> String {
    let was = match layout(source) {
        Some(named) => format!("{} {}", audio_format(source), short_layout(&named)),
        None => audio_format(source).to_owned(),
    };

    let Some(encode) = encode else {
        return was;
    };

    match encode.encoded_channels(source.channels) {
        Some(channels) => format!("{was} → {} {}", encode.codec, channels_label(channels)),
        None => format!("{was} → {}", encode.codec),
    }
}

const SWITCH: Id = Id::new("processing.audio_encode");
const ADD_COPY: Id = Id::new("processing.audio_encode.add_copy");
const CODEC: Id = Id::new("processing.audio_encode.codec");
const BITRATE: Id = Id::new("processing.audio_encode.bitrate");
const CHANNELS: Id = Id::new("processing.audio_encode.channels");

/// The header's button that adds a track derived from `track`
fn add_encoded_copy<'a>(focus: &Focus, track: TrackRef) -> Element<'a, Message> {
    let add = widgets::glyph_button(theme::icon::COPY_PLUS).on_press(Message::AddDerived(track));

    focus.control(
        FocusArea::Right,
        ADD_COPY,
        widgets::hinted(add, "add encoded copy"),
    )
}

/// The encode section: the switch, then the codec, the rate and the
/// channels. A lossless codec has no rate picker. A track with nothing to
/// mix down has no channels picker.
///
/// A derived track is made of its encode alone. Its section has no switch
/// and no `copy-plus`
pub(super) fn view<'a>(
    track: TrackRef,
    source: &AudioTrack,
    intents: Option<&Intents>,
    focus: &Focus,
) -> Element<'a, Message> {
    let set = intents.and_then(Intents::audio_encode);
    let edit = move |edit| Message::AudioEdit(track, edit);
    let summary = summary(source, set);
    let header = if track.is_derived() {
        super::switchless_header("Encode", summary)
    } else {
        super::header(
            focus,
            SWITCH,
            "Encode",
            set.is_some(),
            move |on| edit(AudioEdit::Encode(on)),
            summary,
            Some(add_encoded_copy(focus, track)),
        )
    };
    let Some(encode) = set else {
        return super::section(header, false);
    };

    let codec = super::picker(
        focus,
        CODEC,
        AudioCodec::ALL.to_vec(),
        Some(encode.codec),
        move |codec| edit(AudioEdit::Codec(codec)),
    )
    .hint(codec_hint);
    let mut body = column![header, super::labelled("Codec", None, codec)].spacing(8);

    // a rate set outside the picker is listed too, so the picker shows it
    let mut rates = rate_presets(encode, source);
    rates.extend(encode.bitrate_kbps.filter(|kbps| !rates.contains(kbps)));
    rates.sort_unstable();
    if !rates.is_empty() {
        let rate = super::picker(
            focus,
            BITRATE,
            rates.into_iter().map(Kbps).collect::<Vec<_>>(),
            encode.bitrate_kbps.map(Kbps),
            move |Kbps(kbps)| edit(AudioEdit::Bitrate(kbps)),
        );
        let hint = Some("more kbps keeps more of the sound and makes a larger track");
        body = body.push(super::labelled("Bitrate", hint, rate));
    }

    let entry = |downmix| Channels {
        downmix,
        encoded: AudioEncode { downmix, ..encode }.encoded_channels(source.channels),
    };
    let layout = source.channel_layout.as_deref();
    let entries: Vec<Channels> = downmixes(encode.codec, source.channels, layout)
        .into_iter()
        .map(entry)
        .collect();
    if entries.len() > 1 {
        let chosen = Some(entry(encode.downmix)).filter(|chosen| entries.contains(chosen));
        let mix = super::picker(
            focus,
            CHANNELS,
            entries,
            chosen,
            move |channels: Channels| edit(AudioEdit::Downmix(channels.downmix)),
        );
        let hint = Some(
            "mixes the sound down to fewer channels, such as stereo for headphones or TV speakers",
        );
        body = body.push(super::labelled("Channels", hint, mix));
    }

    super::section(body, true)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::audio;

    use super::*;

    /// A probed track of `codec` with `channels` channels in `layout`
    fn source(codec: &str, channels: u32, layout: &str) -> AudioTrack {
        let Track::Audio(mut track) = audio(1) else {
            unreachable!()
        };
        track.common.codec = codec.to_owned();
        track.channels = Some(channels);
        track.channel_layout = Some(layout.to_owned());
        track.sample_rate = Some(48_000);

        track
    }

    /// The encode `edits` leave behind on `source`, after the switch turns
    /// the section on
    fn switched_on(source: &AudioTrack, edits: &[AudioEdit]) -> AudioEncode {
        let mut intents = audio_edited(None, source, AudioEdit::Encode(true));
        for edit in edits {
            intents = audio_edited(Some(&intents), source, *edit);
        }

        intents.audio_encode().expect("the section is on")
    }

    fn encode(codec: AudioCodec, kbps: Option<u32>, downmix: Option<Downmix>) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps: kbps,
            downmix,
        }
    }

    #[test]
    fn the_switch_starts_a_lossless_track_at_flac_and_a_lossy_one_at_ac3() {
        let truehd = source("truehd", 8, "7.1");
        assert_eq!(
            switched_on(&truehd, &[]),
            encode(AudioCodec::Flac, None, None)
        );
        let eac3 = source("eac3", 6, "5.1(side)");
        assert_eq!(
            switched_on(&eac3, &[]),
            encode(AudioCodec::Ac3, Some(640), None)
        );

        let on = audio_edited(None, &truehd, AudioEdit::Encode(true));
        let off = audio_edited(Some(&on), &truehd, AudioEdit::Encode(false));
        assert!(off.is_empty());
    }

    #[test]
    fn the_switch_leaves_a_sync_beside_it_alone() {
        let truehd = source("truehd", 8, "7.1");
        let synced = Intents::Audio(AudioIntents::default()).with_sync(Some(Default::default()));
        let both = audio_edited(Some(&synced), &truehd, AudioEdit::Encode(true));
        assert_eq!(both.sync(), synced.sync());
        assert!(both.encode().is_some());

        let off = audio_edited(Some(&both), &truehd, AudioEdit::Encode(false));
        assert_eq!(off, synced);
    }

    #[test]
    fn a_section_that_is_off_takes_no_edit() {
        let truehd = source("truehd", 8, "7.1");
        let edits = [
            AudioEdit::Codec(AudioCodec::Opus),
            AudioEdit::Bitrate(256),
            AudioEdit::Downmix(Some(Downmix::Stereo)),
        ];
        for edit in edits {
            assert!(audio_edited(None, &truehd, edit).is_empty(), "{edit:?}");
        }
    }

    #[test]
    fn a_codec_or_a_downmix_takes_a_rate_its_picker_offers() {
        let truehd = source("truehd", 8, "7.1");
        let codec = AudioEdit::Codec;
        let mix = |downmix| AudioEdit::Downmix(Some(downmix));

        // the highest of the codec's rates for the channels it writes
        let opus = switched_on(&truehd, &[codec(AudioCodec::Opus)]);
        assert_eq!(opus, encode(AudioCodec::Opus, Some(512), None));
        let ac3 = switched_on(&truehd, &[codec(AudioCodec::Ac3)]);
        assert_eq!(ac3, encode(AudioCodec::Ac3, Some(640), None));

        // a picked rate stays while the picker still offers it
        let picked = [
            codec(AudioCodec::Ac3),
            AudioEdit::Bitrate(448),
            codec(AudioCodec::Eac3),
        ];
        assert_eq!(switched_on(&truehd, &picked).bitrate_kbps, Some(1024));
        let kept = [
            codec(AudioCodec::Eac3),
            AudioEdit::Bitrate(640),
            codec(AudioCodec::Ac3),
        ];
        assert_eq!(switched_on(&truehd, &kept).bitrate_kbps, Some(640));

        // stereo takes a stereo rate, and FLAC takes none
        let stereo = [codec(AudioCodec::Ac3), mix(Downmix::Stereo)];
        assert_eq!(
            switched_on(&truehd, &stereo),
            encode(AudioCodec::Ac3, Some(256), Some(Downmix::Stereo))
        );
        let flac = [
            codec(AudioCodec::Ac3),
            mix(Downmix::Stereo),
            codec(AudioCodec::Flac),
        ];
        assert_eq!(
            switched_on(&truehd, &flac),
            encode(AudioCodec::Flac, None, Some(Downmix::Stereo))
        );
    }

    #[test]
    fn the_channels_picker_offers_each_downmix_to_fewer_channels() {
        let both = [None, Some(Downmix::Surround51), Some(Downmix::Stereo)];
        assert_eq!(downmixes(AudioCodec::Flac, Some(8), None), both);
        // AC-3 writes 5.1 at most, so a downmix to 5.1 asks for nothing
        assert_eq!(
            downmixes(AudioCodec::Ac3, Some(8), None),
            [None, Some(Downmix::Stereo)]
        );
        assert_eq!(
            downmixes(AudioCodec::Flac, Some(6), None),
            [None, Some(Downmix::Stereo)]
        );
        assert_eq!(downmixes(AudioCodec::Ac3, Some(6), Some("hexagonal")), both);
        assert_eq!(downmixes(AudioCodec::Flac, Some(2), None), [None]);
        assert_eq!(
            downmixes(AudioCodec::Opus, None, None),
            both,
            "unknown channels"
        );

        // a downmix the new codec does not offer is dropped
        let truehd = source("truehd", 8, "7.1");
        let edits = [
            AudioEdit::Downmix(Some(Downmix::Surround51)),
            AudioEdit::Codec(AudioCodec::Eac3),
        ];
        assert_eq!(
            switched_on(&truehd, &edits),
            encode(AudioCodec::Eac3, Some(1024), None)
        );
    }

    #[test]
    fn the_rate_picker_offers_the_usual_rates_of_each_codec() {
        let rates = |codec, source: &AudioTrack, downmix| {
            rate_presets(encode(codec, None, downmix), source)
        };
        let truehd = source("truehd", 8, "7.1");
        let stereo = source("flac", 2, "stereo");

        assert!(rates(AudioCodec::Flac, &truehd, None).is_empty());
        assert_eq!(rates(AudioCodec::Ac3, &truehd, None), [448, 640]);
        assert_eq!(rates(AudioCodec::Eac3, &truehd, None), [640, 768, 1024]);
        assert_eq!(rates(AudioCodec::Opus, &truehd, None), [384, 512]);
        assert_eq!(rates(AudioCodec::Aac, &truehd, None), [480, 640]);
        let to_51 = Some(Downmix::Surround51);
        assert_eq!(rates(AudioCodec::Opus, &truehd, to_51), [288, 384]);

        for codec in [AudioCodec::Ac3, AudioCodec::Eac3, AudioCodec::Aac] {
            assert_eq!(rates(codec, &stereo, None), [192, 256], "{codec}");
        }
        assert_eq!(rates(AudioCodec::Opus, &stereo, None), [96, 128]);
        let to_stereo = Some(Downmix::Stereo);
        assert_eq!(rates(AudioCodec::Ac3, &truehd, to_stereo), [192, 256]);
        assert_eq!(Kbps(640).to_string(), "640 kbps");
    }

    #[test]
    fn the_summary_names_what_the_track_is_and_becomes() {
        let truehd = source("truehd", 8, "7.1");
        assert_eq!(summary(&truehd, None), "TrueHD 7.1");
        let ac3 = encode(AudioCodec::Ac3, Some(640), None);
        assert_eq!(summary(&truehd, Some(ac3)), "TrueHD 7.1 → AC-3 5.1");
        let stereo = encode(AudioCodec::Opus, Some(128), Some(Downmix::Stereo));
        assert_eq!(summary(&truehd, Some(stereo)), "TrueHD 7.1 → Opus 2.0");

        let eac3 = source("eac3", 6, "5.1(side)");
        let flac = encode(AudioCodec::Flac, None, None);
        assert_eq!(summary(&eac3, Some(flac)), "E-AC-3 5.1 → FLAC 5.1");

        // a track the probe did not count
        let mut uncounted = source("truehd", 8, "7.1");
        (uncounted.channels, uncounted.channel_layout) = (None, None);
        assert_eq!(summary(&uncounted, Some(flac)), "TrueHD → FLAC");
    }
}
