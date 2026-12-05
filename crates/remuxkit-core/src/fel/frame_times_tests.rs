//! The times file: what its writer writes reads back, a file in the
//! format's documented form reads, and each line that no times file holds
//! fails with its number

use std::path::Path;

use super::frame_times::{FrameTimesError, LineFault, read_frame_times, write_frame_times};

/// The nanoseconds of a frame at 24000/1001 frames a second, cut to a whole
/// nanosecond
const FRAME_NANOS: u64 = 41_708_333;

/// The first line of a times file
const HEADER: &str = "# timestamp format v2";

/// The times of a file of `text`, written into `dir`
fn read_text(dir: &Path, text: &[u8]) -> Result<Vec<u64>, FrameTimesError> {
    let path = dir.join("times.txt");
    std::fs::write(&path, text).unwrap();

    read_frame_times(&path)
}

/// The line and the fault at which the read of a file of `text` fails
fn failure(dir: &Path, text: &[u8]) -> (usize, LineFault) {
    match read_text(dir, text) {
        Err(FrameTimesError::Line { line, fault }) => (line, fault),
        other => panic!("{}: {other:?}", String::from_utf8_lossy(text)),
    }
}

/// A time the writer writes exactly reads back to the nanosecond: 0, a
/// nanosecond, the last nanosecond of a millisecond, a time past 2^53
/// nanoseconds, where a double holds no odd nanosecond, and the latest
/// time that 64 bits count. So do 5,000 frames at 24000/1001 frames a
/// second, each at its nearest nanosecond
#[test]
fn the_exact_times_the_writer_writes_read_back_to_the_nanosecond() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("times.txt");
    let awkward = [
        0,
        1,
        999_999,
        1_000_000,
        FRAME_NANOS,
        (1 << 53) + 1,
        (1 << 53) + 999_999,
        u64::MAX,
    ];
    write_frame_times(&path, &awkward, None).unwrap();
    assert_eq!(read_frame_times(&path).unwrap(), awkward);

    let film: Vec<u64> = (0..5000u64)
        .map(|frame| (frame * 1_001_000_000_000 + 12_000) / 24_000)
        .collect();
    write_frame_times(&path, &film, None).unwrap();
    assert_eq!(read_frame_times(&path).unwrap(), film);
}

/// On a frame grid the writer moves each time within its own millisecond
/// and puts the frames one frame apart. The read gives those times: 5,000
/// frames at 24000/1001 frames a second, from 1 s, in whole milliseconds,
/// read back each in its own millisecond and each a frame after the one
/// ahead of it
#[test]
fn the_times_the_writer_puts_on_a_frame_grid_read_back_in_their_milliseconds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("times.txt");
    let millis: Vec<u64> = (0..5000u64)
        .map(|frame| 1000 + (frame * 1_001_000 + 12_000) / 24_000)
        .collect();
    let given: Vec<u64> = millis.iter().map(|millis| millis * 1_000_000).collect();
    write_frame_times(&path, &given, Some(FRAME_NANOS)).unwrap();

    let read = read_frame_times(&path).unwrap();
    let in_millis: Vec<u64> = (read.iter())
        .map(|nanos| (nanos + 500_000) / 1_000_000)
        .collect();
    assert_eq!(in_millis, millis);
    assert!(read.windows(2).all(|pair| pair[1] - pair[0] == FRAME_NANOS));
}

/// A file of the documented form: its header, then a time in milliseconds
/// on each line, with a fraction or without one. Lines may end in CR LF and
/// hold spaces around a time. A blank line and a line that starts with `#`
/// hold no time. A fraction's digits past the sixth round to the nearest
/// nanosecond, a half up
#[test]
fn a_file_of_the_formats_documented_form_reads() {
    let dir = tempfile::tempdir().unwrap();
    let text = [
        HEADER,
        "0",
        "# a comment",
        "",
        "  41.708333  ",
        "83.4166665",
        "125.0000004",
        "125.0000005",
        "200.5",
        "1001",
    ]
    .join("\r\n");
    assert_eq!(
        read_text(dir.path(), text.as_bytes()).unwrap(),
        [
            0,
            41_708_333,
            83_416_667,
            125_000_000,
            125_000_001,
            200_500_000,
            1_001_000_000
        ]
    );

    // the header's older form, and spaces in it. A minus sign ahead of 0
    // leaves it 0
    for header in [
        "# timecode format v2",
        "#timestamp format v2",
        "#  timestamp  format v2, of one track",
    ] {
        let text = format!("{header}\n-0\n5\n");
        assert_eq!(
            read_text(dir.path(), text.as_bytes()).unwrap(),
            [0, 5_000_000],
            "{header}"
        );
    }

    assert_eq!(
        read_text(dir.path(), HEADER.as_bytes()).unwrap(),
        Vec::<u64>::new()
    );
}

/// A line that no times file holds fails the read, by the line's number
/// counted from 1, blank lines and comments among them: a first line that
/// is not the header, a line that holds no time, a time below 0, a time
/// past what 64 bits of nanoseconds count, and a time no later than the
/// time ahead of it
#[test]
fn each_line_that_no_times_file_holds_fails_with_its_number() {
    let dir = tempfile::tempdir().unwrap();
    let after_header = |lines: &[&str]| format!("{HEADER}\n{}\n", lines.join("\n")).into_bytes();
    use LineFault::{BelowZero, NoHeader, NoTime, NotRising, TooLate};

    assert_eq!(failure(dir.path(), b""), (1, NoHeader));
    assert_eq!(failure(dir.path(), b"0\n42\n"), (1, NoHeader));
    for header in [
        "# timestamp format v1",
        "# timestamp format v20",
        "timestamp format v2",
    ] {
        let text = format!("{header}\n0\n");
        assert_eq!(
            failure(dir.path(), text.as_bytes()),
            (1, NoHeader),
            "{header}"
        );
    }

    for no_time in [
        "4x", "1.2.3", "1.", ".5", "1e3", "+5", "--5", "-", "5 ms", "4,5",
    ] {
        let text = after_header(&["0", "", "# a comment", no_time]);
        assert_eq!(failure(dir.path(), &text), (5, NoTime), "{no_time}");
    }

    assert_eq!(
        failure(dir.path(), b"# timestamp format v2\n\xFF\n"),
        (2, NoTime)
    );

    for below_zero in ["-5", "-0.000001"] {
        let text = after_header(&[below_zero]);
        assert_eq!(failure(dir.path(), &text), (2, BelowZero), "{below_zero}");
    }

    // u64::MAX nanoseconds are 18446744073709.551615 ms
    for too_late in [
        "18446744073709.551616",
        "18446744073709.5516155",
        "18446744073710",
        "18446744073709551616",
    ] {
        let text = after_header(&[too_late]);
        assert_eq!(failure(dir.path(), &text), (2, TooLate), "{too_late}");
    }

    for not_rising in [["5", "5"], ["5", "4.999999"]] {
        let text = after_header(&not_rising);
        assert_eq!(failure(dir.path(), &text), (3, NotRising), "{not_rising:?}");
    }

    let message = read_text(dir.path(), &after_header(&["0", "x"]));
    assert_eq!(
        message.unwrap_err().to_string(),
        "line 3 of the times file holds no time"
    );
}

/// A file that is not there fails the read as a file that cannot be read
#[test]
fn a_times_file_that_is_not_there_does_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let read = read_frame_times(&dir.path().join("none.txt"));

    let Err(FrameTimesError::Unread(_)) = &read else {
        panic!("{read:?}");
    };
    let message = read.unwrap_err().to_string();
    assert!(
        message.starts_with("the times file cannot be read: "),
        "{message}"
    );
}
