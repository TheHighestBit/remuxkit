use super::encode::{LENGTH_SLACK_SECS, START_SLACK_SECS, length_bounds};
use crate::job::Divergence;
use crate::probe::AudioTrack;
use crate::spec::{AudioCodec, AudioEncode};

/// How late an encoded track may start when its sync moves its start
/// before 0, in seconds. The mux drops every frame that begins before 0.
/// The track then starts with the first frame that begins after 0, which
/// can be a whole frame late. The longest frame ffmpeg writes is a
/// FLAC's, at 105 ms
const CUT_START_SLACK_SECS: f64 = 0.15;

/// What `check` needs to know of the output container to check an
/// encoded track's times in it
pub(crate) struct Placement {
    /// How far the output moves every time of the track, in seconds. That
    /// is the shift of the track's sync and the move of its file's times
    pub(crate) shift_secs: f64,
    /// When the first video track starts: where its source file puts it in
    /// the output, then where the output has it. `check` compares how long
    /// after the video the encoded track starts, by the source and in the
    /// output. `None` when either start is unknown. The track's start is
    /// then not checked
    pub(crate) video_starts: Option<(f64, f64)>,
}

/// What is wrong with `written`, the track ffmpeg made of `source` for
/// `encode`. The codec, the channels, the bit depth, the bitrate and the
/// length are checked. `placement` is given for a track in the container,
/// whose start is checked too. A file of its own has no start. A value
/// the probe does not know on either side is not checked
pub(crate) fn check(
    encode: &AudioEncode,
    source: &AudioTrack,
    written: &AudioTrack,
    placement: Option<&Placement>,
) -> Vec<Divergence> {
    let diverged = |field: &str, expected: String, actual: String| Divergence {
        track: None,
        field: field.to_owned(),
        expected,
        actual,
    };
    let codec = encode.codec;
    // a track of another codec is not the encode, and every other check
    // would only say so again
    if written.common.codec != codec.probe_name() {
        let expected = codec.probe_name().to_owned();
        return vec![diverged("codec", expected, written.common.codec.clone())];
    }

    let mut out = Vec::new();
    let channels = encode.encoded_channels(source.channels);
    if let (Some(expected), Some(actual)) = (channels, written.channels)
        && expected != actual
    {
        out.push(diverged(
            "channels",
            expected.to_string(),
            actual.to_string(),
        ));
    }

    // a lossless encode holds every bit of its source. It may hold more:
    // ffmpeg's FLAC is 16 or 24 bits wide
    if codec.is_lossless()
        && let (Some(expected), Some(actual)) = (source.bit_depth, written.bit_depth)
        && actual < expected
    {
        out.push(diverged(
            "bit depth",
            expected.to_string(),
            actual.to_string(),
        ));
    }

    // ffmpeg writes AC-3 and E-AC-3 at exactly the rate asked
    if matches!(codec, AudioCodec::Ac3 | AudioCodec::Eac3)
        && let (Some(kbps), Some(actual)) = (encode.bitrate_kbps, written.common.bit_rate)
    {
        let expected = u64::from(kbps) * 1000;
        if actual.abs_diff(expected) * 100 > expected {
            let actual = (actual + 500) / 1000;
            out.push(diverged(
                "bitrate",
                format!("{kbps} kbps"),
                format!("{actual} kbps"),
            ));
        }
    }

    // the start a track in the container is expected at: its source's,
    // moved by its sync
    let start = source.common.start_secs;
    let shifted = placement.zip(start).map(|(p, start)| start + p.shift_secs);
    // the mux drops the audio a sync moves before 0, so the track is that
    // much shorter
    let dropped = shifted.map_or(0.0, |start| (-start).max(0.0));

    // an ADTS file stores no length. The probe guesses one from the
    // bitrate
    let stores_length = placement.is_some() || codec != AudioCodec::Aac;
    let length = written.common.duration_secs.map(|length| match placement {
        // the length of a track in the output is the muxer's tag, which
        // counts from the track's start
        Some(_) => length,
        // the length of a file of its own counts from 0. Only an Ogg
        // file starts later than that
        None => length - written.common.start_secs.unwrap_or(0.0).max(0.0),
    });
    if stores_length
        && let (Some((shortest, longest)), Some(actual)) = (length_bounds(&source.common), length)
    {
        let (shortest, longest) = (shortest - dropped, longest - dropped);
        if actual < shortest - LENGTH_SLACK_SECS || actual > longest + LENGTH_SLACK_SECS {
            out.push(diverged(
                "length",
                format!("{longest:.1} s"),
                format!("{actual:.1} s"),
            ));
        }
    }

    let video_starts = placement.and_then(|p| p.video_starts);
    if let (Some(shifted), Some(actual), Some((in_source, in_output))) =
        (shifted, written.common.start_secs, video_starts)
    {
        let expected = shifted.max(0.0) - in_source;
        let actual = actual - in_output;
        let late_by = if dropped > 0.0 {
            CUT_START_SLACK_SECS
        } else {
            START_SLACK_SECS
        };
        if actual < expected - START_SLACK_SECS || actual > expected + late_by {
            out.push(diverged(
                "start",
                format!("{expected:.3} s"),
                format!("{actual:.3} s"),
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Track;
    use crate::testing::audio;

    /// A probed track of `codec` that starts at `start`. Its probe gives
    /// it a length of `secs`
    fn probed(codec: &str, channels: u32, start: f64, secs: f64) -> AudioTrack {
        let Track::Audio(mut probed) = audio(1) else {
            unreachable!()
        };
        probed.common.codec = codec.to_owned();
        probed.common.language = Some("eng".to_owned());
        probed.common.duration_secs = Some(secs);
        probed.common.start_secs = Some(start);
        probed.channels = Some(channels);
        probed.channel_layout = Some("5.1".to_owned());
        probed.sample_rate = Some(48_000);

        probed
    }

    fn encode(codec: AudioCodec, bitrate_kbps: Option<u32>) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        }
    }

    /// A track in a container whose video starts at 0, as its source's does
    fn placed(shift_secs: f64) -> Placement {
        Placement {
            shift_secs,
            video_starts: Some((0.0, 0.0)),
        }
    }

    fn lines(
        encode: AudioEncode,
        source: &AudioTrack,
        written: &AudioTrack,
        placement: Option<&Placement>,
    ) -> Vec<String> {
        let found = check(&encode, source, written, placement);
        found.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn an_encode_is_checked_by_its_codec_channels_depth_and_rate() {
        let none = Vec::<String>::new();
        let at_0 = placed(0.0);
        let mut truehd = probed("truehd", 8, 0.0, 5400.0);
        truehd.bit_depth = Some(24);
        let flac = encode(AudioCodec::Flac, None);
        let mut made = probed("flac", 8, 0.0, 5400.02);
        made.bit_depth = Some(24);
        assert_eq!(lines(flac, &truehd, &made, Some(&at_0)), none);

        // the track as it was: only the codec is named
        assert_eq!(
            lines(flac, &truehd, &truehd, Some(&at_0)),
            ["codec: expected flac, got truehd"]
        );

        // a FLAC holds every bit of its source, and may hold more
        made.bit_depth = Some(16);
        assert_eq!(
            lines(flac, &truehd, &made, Some(&at_0)),
            ["bit depth: expected 24, got 16"]
        );
        truehd.bit_depth = Some(20);
        made.bit_depth = Some(24);
        assert_eq!(lines(flac, &truehd, &made, Some(&at_0)), none);
        truehd.bit_depth = None;
        made.bit_depth = Some(16);
        assert_eq!(lines(flac, &truehd, &made, Some(&at_0)), none, "unknown");

        // AC-3 writes six channels at most, at exactly its rate
        let ac3 = encode(AudioCodec::Ac3, Some(640));
        let mut made = probed("ac3", 6, 0.0, 5400.0);
        made.common.bit_rate = Some(639_000);
        assert_eq!(lines(ac3, &truehd, &made, Some(&at_0)), none);
        made.channels = Some(8);
        made.common.bit_rate = Some(448_000);
        assert_eq!(
            lines(ac3, &truehd, &made, Some(&at_0)),
            [
                "channels: expected 6, got 8",
                "bitrate: expected 640 kbps, got 448 kbps"
            ]
        );

        // a downmix that was asked for
        let stereo = AudioEncode {
            downmix: Some(crate::spec::Downmix::Stereo),
            ..encode(AudioCodec::Opus, Some(128))
        };
        let made = probed("opus", 6, 0.0, 5400.0);
        assert_eq!(
            lines(stereo, &truehd, &made, Some(&at_0)),
            ["channels: expected 2, got 6"]
        );
    }

    #[test]
    fn an_encoded_tracks_times_follow_its_source_and_its_sync() {
        let none = Vec::<String>::new();
        // an AC-3 that starts a second in and runs for three, as mkvmerge
        // tags it. The times below are the shipped tools' own
        let source = probed("ac3", 6, 1.0, 3.008);
        let opus = encode(AudioCodec::Opus, Some(256));
        let made = |start, secs| probed("opus", 6, start, secs);

        let unsynced = placed(0.0);
        let clean = made(1.001, 3.009);
        assert_eq!(lines(opus, &source, &clean, Some(&unsynced)), none);
        assert_eq!(
            lines(opus, &source, &made(1.2, 3.009), Some(&unsynced)),
            ["start: expected 1.000 s, got 1.200 s"]
        );
        assert_eq!(
            lines(opus, &source, &made(1.001, 0.5), Some(&unsynced)),
            ["length: expected 3.0 s, got 0.5 s"]
        );

        // a second and a half later
        let later = placed(1.5);
        assert_eq!(
            lines(opus, &source, &made(2.501, 3.009), Some(&later)),
            none
        );
        assert_eq!(
            lines(opus, &source, &clean, Some(&later)),
            ["start: expected 2.500 s, got 1.001 s"]
        );

        // a second and a half earlier: the mux drops the half second that
        // falls before 0, in whole frames. A FLAC's first kept frame
        // started 76 ms in
        let earlier = placed(-1.5);
        assert_eq!(
            lines(opus, &source, &made(0.001, 2.509), Some(&earlier)),
            none
        );
        let flac = encode(AudioCodec::Flac, None);
        let cut = probed("flac", 6, 0.076, 2.427);
        assert_eq!(lines(flac, &source, &cut, Some(&earlier)), none);
        assert_eq!(
            lines(opus, &source, &clean, Some(&earlier)),
            ["start: expected 0.000 s, got 1.001 s"]
        );
        assert_eq!(
            lines(opus, &source, &made(0.001, 0.2), Some(&earlier)),
            ["length: expected 2.5 s, got 0.2 s"]
        );

        // a file cut from a longer one: every track starts 977 ms later,
        // in the source and in the output
        let cut_source = probed("ac3", 6, 1.977, 3.008);
        let in_cut = Placement {
            shift_secs: 0.0,
            video_starts: Some((0.977, 0.977)),
        };
        let kept = made(1.978, 3.009);
        assert_eq!(lines(opus, &cut_source, &kept, Some(&in_cut)), none);
        // the output's video moved to 0 and the audio stayed
        let video_moved = Placement {
            shift_secs: 0.0,
            video_starts: Some((0.977, 0.0)),
        };
        assert_eq!(
            lines(opus, &cut_source, &kept, Some(&video_moved)),
            ["start: expected 1.000 s, got 1.978 s"]
        );

        // a video start the probe does not know leaves the start unchecked
        let unknown = Placement {
            shift_secs: 0.0,
            video_starts: None,
        };
        assert_eq!(
            lines(opus, &source, &made(2.0, 3.009), Some(&unknown)),
            none
        );
    }

    #[test]
    fn a_late_tracks_length_may_count_from_0_or_from_its_start() {
        let none = Vec::<String>::new();
        let flac = encode(AudioCodec::Flac, None);
        let at_0 = placed(0.0);
        // ten minutes of audio that start half a minute in. ffmpeg tags
        // the track with its end, and mkvmerge with its length
        let by_ffmpeg = probed("ac3", 6, 30.0, 630.0);
        let by_mkvmerge = probed("ac3", 6, 30.0, 600.0);
        let made = probed("flac", 6, 30.0, 600.0);
        let half = probed("flac", 6, 30.0, 300.0);

        assert_eq!(lines(flac, &by_ffmpeg, &made, Some(&at_0)), none);
        assert_eq!(lines(flac, &by_mkvmerge, &made, Some(&at_0)), none);
        assert_eq!(
            lines(flac, &by_ffmpeg, &half, Some(&at_0)),
            ["length: expected 630.0 s, got 300.0 s"]
        );
        assert_eq!(
            lines(flac, &by_mkvmerge, &half, Some(&at_0)),
            ["length: expected 600.0 s, got 300.0 s"]
        );

        // an Ogg file keeps the start and stores the end
        let opus = encode(AudioCodec::Opus, Some(256));
        let ogg = probed("opus", 6, 30.0, 630.0);
        assert_eq!(lines(opus, &by_mkvmerge, &ogg, None), none);
        assert_eq!(lines(opus, &by_ffmpeg, &ogg, None), none);
        assert_eq!(
            lines(opus, &by_mkvmerge, &probed("opus", 6, 30.0, 330.0), None),
            ["length: expected 600.0 s, got 300.0 s"]
        );
    }

    #[test]
    fn a_file_of_its_own_has_no_start_and_an_adts_file_no_length() {
        let none = Vec::<String>::new();
        let source = probed("ac3", 6, 1.0, 3.008);

        // a bare FLAC starts at 0 wherever its track did
        let flac = encode(AudioCodec::Flac, None);
        let bare = probed("flac", 6, 0.0, 3.003);
        assert_eq!(lines(flac, &source, &bare, None), none);
        assert_eq!(
            lines(flac, &source, &probed("flac", 6, 0.0, 0.5), None),
            ["length: expected 3.0 s, got 0.5 s"]
        );

        // the probe guesses an ADTS file's length from its bitrate
        let aac = encode(AudioCodec::Aac, Some(256));
        let guessed = probed("aac", 6, 0.0, 9.9);
        assert_eq!(lines(aac, &source, &guessed, None), none);
        // a Matroska track of AAC has its length stored
        let kept = probed("aac", 6, 1.0, 9.9);
        assert_eq!(
            lines(aac, &source, &kept, Some(&placed(0.0))),
            ["length: expected 3.0 s, got 9.9 s"]
        );
    }
}
