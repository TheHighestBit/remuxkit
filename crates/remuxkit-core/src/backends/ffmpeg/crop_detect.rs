use std::ffi::OsString;
use std::path::Path;

use tokio::process::Command;
use tokio::task::JoinSet;

use super::{GLOBAL, file};
use crate::backends::{TOOL_TIMEOUT, output_within};
use crate::error::Error;
use crate::spec::PictureCrop;
use crate::tools::Tools;

/// How many places of a track the detection reads. A film can have scenes
/// with a taller picture, and one place may show only the smaller one
const PLACES: u32 = 12;

/// How many places the detection reads at once. On a 4K film on a SATA SSD,
/// 4 at once took 4.3 s, and one at a time 10.5 s. 12 at once were no faster
/// than 4 [measured]
const PLACES_AT_ONCE: usize = 4;

/// How many threads the decoder of one place runs. Each thread holds frames
/// of its own. On a 4K film, the decoders of 4 places took 1.7 GB so, and
/// 3.2 GB with ffmpeg's own count on 12 logical cores [measured]
const DECODER_THREADS: &str = "4";

/// How many frames the detection reads at each place. `cropdetect` prints
/// no line for the first two frames it reads
const FRAMES_AT_A_PLACE: &str = "24";

/// The columns and rows of a frame that hold its picture, as one line of
/// `cropdetect` gives them. The last column and the last row are part of
/// the picture
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PictureArea {
    first_column: u32,
    last_column: u32,
    first_row: u32,
    last_row: u32,
}

/// The crop that cuts the black bars off a video track. `None` when the
/// picture has no bars.
///
/// `stream` is ffmpeg's index of the track in `input`. `shown_size` is the
/// width and height the container shows the picture at
pub(crate) async fn detect_crop(
    tools: &Tools,
    input: &Path,
    stream: u32,
    shown_size: (u32, u32),
    duration_secs: Option<f64>,
) -> Result<Option<PictureCrop>, Error> {
    let failed = |reason: String| Error::CropDetection {
        path: input.to_owned(),
        reason,
    };

    let mut left = places(duration_secs).into_iter();
    // a failure drops the set, which kills the runs still in it
    let mut running = JoinSet::new();
    let mut areas = Vec::new();
    loop {
        for place_secs in left.by_ref().take(PLACES_AT_ONCE - running.len()) {
            let mut cmd = tools.ffmpeg.command();
            cmd.args(GLOBAL).args(place_args(input, stream, place_secs));
            running.spawn(picture_areas(cmd));
        }
        let Some(ended) = running.join_next().await else {
            break;
        };

        let found = ended.expect("the read of a place does not panic");
        areas.extend(found.map_err(failed)?);
    }

    Ok(covering_crop(&areas, shown_size))
}

/// The picture area of each frame that `cmd` reads, ffmpeg's run at one
/// place. `Err` holds why the run failed
async fn picture_areas(mut cmd: Command) -> Result<Vec<PictureArea>, String> {
    let output = output_within(TOOL_TIMEOUT, &mut cmd)
        .await
        .map_err(|_| {
            let secs = TOOL_TIMEOUT.as_secs();
            format!("ffmpeg did not answer in {secs} seconds")
        })?
        .map_err(|error| format!("ffmpeg could not be started: {error}"))?;
    let log = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let last_line = log.lines().last().unwrap_or("ffmpeg failed");
        return Err(last_line.trim().to_owned());
    }

    Ok(log.lines().filter_map(picture_area).collect())
}

/// The seconds into the track of each place the detection reads. Without
/// a duration, the detection reads the start of the track alone
fn places(duration_secs: Option<f64>) -> Vec<f64> {
    match duration_secs {
        Some(duration) if duration > 0.0 => (0..PLACES)
            .map(|place| duration * (f64::from(place) + 0.5) / f64::from(PLACES))
            .collect(),
        _ => vec![0.0],
    }
}

/// ffmpeg's arguments after the global ones, for the detection at
/// `place_secs` into `stream` of `input`. The seek comes before the input,
/// so ffmpeg jumps to the place without decoding what lies before it
fn place_args(input: &Path, stream: u32, place_secs: f64) -> Vec<OsString> {
    let seek = format!("{place_secs:.3}");
    let mut args: Vec<OsString> = vec!["-threads".into(), DECODER_THREADS.into()];
    args.extend(["-ss".into(), seek.into(), "-i".into(), file(input)]);
    args.extend(["-map".into(), format!("0:{stream}").into()]);
    let detection = ["-frames:v", FRAMES_AT_A_PLACE, "-vf", "cropdetect=round=2"];
    args.extend(detection.map(OsString::from));
    args.extend(["-f", "null", "-"].map(OsString::from));

    args
}

/// The picture area that one line of `cropdetect` gives. `None` for any
/// other line of ffmpeg's log. A black frame has its first column after
/// its last one, and gets `None` too
fn picture_area(line: &str) -> Option<PictureArea> {
    let number = |name: &str| {
        let mut words = line.split_whitespace();
        let value = words.find_map(|word| word.strip_prefix(name))?;
        value.parse::<u32>().ok()
    };
    let area = PictureArea {
        first_column: number("x1:")?,
        last_column: number("x2:")?,
        first_row: number("y1:")?,
        last_row: number("y2:")?,
    };
    let has_picture = area.first_column <= area.last_column && area.first_row <= area.last_row;

    has_picture.then_some(area)
}

/// The crop that leaves the area holding every one of `areas`, in a
/// picture of `width` by `height`. Each offset is rounded down to an even
/// number. `None` without an area, and when no side is cut
fn covering_crop(areas: &[PictureArea], (width, height): (u32, u32)) -> Option<PictureCrop> {
    let first_column = areas.iter().map(|area| area.first_column).min()?;
    let last_column = areas.iter().map(|area| area.last_column).max()?;
    let first_row = areas.iter().map(|area| area.first_row).min()?;
    let last_row = areas.iter().map(|area| area.last_row).max()?;
    let rounded_down_to_even = |offset: u32| u16::try_from(offset & !1).ok();

    let crop = PictureCrop {
        left: rounded_down_to_even(first_column)?,
        right: rounded_down_to_even(width.saturating_sub(1).saturating_sub(last_column))?,
        top: rounded_down_to_even(first_row)?,
        bottom: rounded_down_to_even(height.saturating_sub(1).saturating_sub(last_row))?,
    };

    (crop.offsets() != [0; 4]).then_some(crop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{dev_tools, letterboxed_file};

    /// A line of a scene 1608 rows tall in a 3840 by 2160 picture
    const SCOPE: &str = "[Parsed_cropdetect_0 @ 000001eb86960e00] [info] x1:0 x2:3839 y1:276 \
        y2:1883 w:3840 h:1608 x:0 y:276 pts:1033 t:1.033000 limit:0.094118 crop=3840:1608:0:276";

    /// A line of a scene of a taller picture
    const TALLER: &str = "[Parsed_cropdetect_0 @ 0000026dbb30b640] [info] x1:0 x2:3839 y1:68 \
        y2:2091 w:3840 h:2024 x:0 y:68 pts:1036 t:1.036000 limit:0.094118 crop=3840:2024:0:68";

    /// A line of a dark scene that reads as a narrower picture
    const DARK: &str = "[Parsed_cropdetect_0 @ 000002b84a051500] [info] x1:456 x2:3383 y1:277 \
        y2:1883 w:2928 h:1606 x:456 y:278 pts:1038 t:1.038000 limit:0.094118 \
        crop=2928:1606:456:278";

    fn crop(left: u16, right: u16, top: u16, bottom: u16) -> PictureCrop {
        PictureCrop {
            left,
            right,
            top,
            bottom,
        }
    }

    /// The crop of a 3840 by 2160 picture whose log is `lines`
    fn detected(lines: &[&str]) -> Option<PictureCrop> {
        let areas: Vec<PictureArea> = lines.iter().filter_map(|line| picture_area(line)).collect();

        covering_crop(&areas, (3840, 2160))
    }

    #[test]
    fn a_line_of_cropdetect_gives_the_picture_area_of_a_frame() {
        let area = PictureArea {
            first_column: 0,
            last_column: 3839,
            first_row: 276,
            last_row: 1883,
        };
        assert_eq!(picture_area(SCOPE), Some(area));

        // any other line of the log, and a frame that is black all over
        let other = "Stream #0:0 -> #0:0 (hevc -> wrapped_avframe)";
        assert_eq!(picture_area(other), None);
        let black = "[Parsed_cropdetect_0 @ 0000] x1:3839 x2:0 y1:2159 y2:0 w:-3824 h:-2144";
        assert_eq!(picture_area(black), None);
    }

    #[test]
    fn the_crop_leaves_the_area_that_holds_every_picture_found() {
        assert_eq!(detected(&[SCOPE]), Some(crop(0, 0, 276, 276)));
        // the scenes of the taller picture stay whole
        assert_eq!(detected(&[SCOPE, TALLER, SCOPE]), Some(crop(0, 0, 68, 68)));
        // a dark scene that reads as a smaller picture changes nothing
        assert_eq!(detected(&[SCOPE, DARK]), Some(crop(0, 0, 276, 276)));
    }

    #[test]
    fn an_odd_offset_is_rounded_down_so_no_picture_row_is_cut() {
        assert_eq!(detected(&[DARK]), Some(crop(456, 456, 276, 276)));
    }

    #[test]
    fn a_picture_without_bars_gets_no_crop() {
        let whole = "[Parsed_cropdetect_0 @ 0000] x1:0 x2:3839 y1:0 y2:2159 w:3840 h:2160";
        assert_eq!(detected(&[whole]), None);
        // a bar of one row rounds down to an offset of 0
        let one_row = "[Parsed_cropdetect_0 @ 0000] x1:0 x2:3839 y1:1 y2:2158 w:3840 h:2158";
        assert_eq!(detected(&[one_row]), None);
        assert_eq!(detected(&[]), None, "no frame had a picture");
    }

    #[test]
    fn the_places_are_spread_over_the_track() {
        let spread = places(Some(1200.0));
        assert_eq!(spread.len(), 12);
        assert_eq!((spread[0], spread[11]), (50.0, 1150.0));
        assert_eq!(places(None), [0.0]);
    }

    #[tokio::test]
    async fn the_bars_of_a_letterboxed_picture_are_detected() {
        let tools = dev_tools();
        let dir = tempfile::tempdir().unwrap();
        let file = letterboxed_file(&tools.ffmpeg, dir.path());

        let found = detect_crop(&tools, &file, 0, (320, 240), Some(4.0)).await;
        assert_eq!(found.unwrap(), Some(crop(0, 0, 30, 30)));
    }
}
