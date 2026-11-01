use std::ffi::OsString;
use std::path::PathBuf;

use super::file;
use crate::probe::Rational;

/// A track ffmpeg copies into a file of its own
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CopiedStream {
    /// The input's stream
    pub(crate) stream: u64,
    pub(crate) muxer: &'static str,
    pub(crate) path: PathBuf,
    /// The video's frame rate. `None` for audio, or when it is unknown
    pub(crate) rate: Option<Rational>,
}

/// The arguments that copy each of `streams` of `input` into its file. An
/// AVI file takes the stream's frame rate. Without it the copy keeps the
/// millisecond steps of Matroska, and the AVI muxer writes an empty frame
/// for every step without one
pub(crate) fn extraction_args(input: &std::path::Path, streams: &[CopiedStream]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-i".into(), file(input)];
    for copied in streams {
        let map = format!("0:{}", copied.stream);
        args.extend(["-map", &map, "-c", "copy"].map(OsString::from));
        if let Some(rate) = copied.rate.filter(|_| copied.muxer == "avi") {
            args.extend(["-r".into(), rate.to_string().into()]);
        }

        args.extend(["-f".into(), copied.muxer.into(), file(&copied.path)]);
    }

    args
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::matroska::extract::{Route, route};
    use crate::testing::{self, run_tool};

    /// The clip `name` of the extraction goldens
    fn clip(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/matroska/extract/goldens")
            .join(name)
    }

    /// What ffprobe lists of the first stream of `file`, with `entries`
    fn listed(file: &Path, entries: &str) -> Vec<String> {
        let file = file.to_str().unwrap();
        let args = [
            "-v",
            "error",
            "-select_streams",
            "0",
            "-show_entries",
            entries,
            "-of",
            "csv=p=0",
            file,
        ];
        let (listing, errors) = run_tool(&testing::ffprobe(), &args);
        assert_eq!(errors, "", "{file}");

        listing.lines().map(str::to_owned).collect()
    }

    /// Copies the first track of the clip `name`, which `codec_id` holds,
    /// at `rate`. Returns the file
    fn copied(name: &str, codec_id: &str, rate: Option<Rational>, dir: &Path) -> PathBuf {
        let Some(Route::Ffmpeg(muxer)) = route(codec_id) else {
            panic!("{codec_id} goes through ffmpeg");
        };
        let path = dir.join(format!("out.{muxer}"));
        let stream = CopiedStream {
            stream: 0,
            muxer,
            path: path.clone(),
            rate,
        };
        let args = extraction_args(&clip(name), &[stream]);
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        run_tool(
            &testing::ffmpeg(),
            &[&["-v", "error", "-y"], &args[..]].concat(),
        );

        path
    }

    #[test]
    fn the_codecs_remuxkit_does_not_write_are_copied_whole() {
        for (name, codec_id) in [
            ("wavpack.mkv", "A_WAVPACK4"),
            ("theora.mkv", "V_THEORA"),
            ("vfw.mkv", "V_MS/VFW/FOURCC"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let rate = Rational { num: 10, den: 1 };
            let path = copied(name, codec_id, Some(rate), dir.path());

            let sizes = |file: &Path| listed(file, "packet=size");
            assert_eq!(sizes(&path), sizes(&clip(name)), "{name}: every packet");
        }
    }

    #[test]
    fn an_avi_file_takes_the_frame_rate_and_one_frame_a_frame() {
        let dir = tempfile::tempdir().unwrap();
        let rate = Rational { num: 10, den: 1 };
        let path = copied("vfw.mkv", "V_MS/VFW/FOURCC", Some(rate), dir.path());

        // the clip holds half a second at 10 fps
        let stream = listed(&path, "stream=r_frame_rate,nb_frames");
        assert_eq!(stream, ["10/1,5"]);
    }
}
