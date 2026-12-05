use std::path::Path;

use super::dts_frame_bytes;
use super::types::{MediaInfo, Track};
use crate::backends::ffprobe;
use crate::tools::Tools;

/// ffprobe's name of a Blu-ray's LPCM
const BLURAY_LPCM: &str = "pcm_bluray";

/// The bytes of the header that each packet of a Blu-ray's LPCM starts
/// with
const HEADER_BYTES: usize = 4;

/// The bits of a sample by the top two bits of the header's fourth byte. 0
/// names none (`libavcodec/pcm-bluray.c`)
const BITS_A_SAMPLE: [Option<u8>; 4] = [None, Some(16), Some(20), Some(24)];

/// ffprobe's name of the format of a program stream
const PROGRAM_STREAM: &str = "mpeg";

/// The packets of a track that the read takes, from the track's first. A
/// DVD's PES packet of DTS holds about one frame. A cut one may hold no
/// frame's start, and the next one may end inside the header of the frame
/// it starts
const PACKETS_READ: &str = "%+#4";

/// Reads the first packets of each track of `input` whose start ffprobe
/// does not show, as the file holds them. `info` is the file's probe.
///
/// A Blu-ray LPCM track whose rate ffprobe did not read gets the bits of a
/// sample that its first packet's header states. ffmpeg's decoder reads no
/// header of 20 bits a sample. ffprobe then gives the track no sample
/// format, no rate and no channels [measured].
///
/// A DTS track of a program stream gets the bytes ahead of its first frame.
/// ffmpeg's parser drops them, so its stream does not show them [measured].
/// The read turns the parser off. A transport stream's DTS is not read. A
/// Blu-ray's PES packet of DTS starts with a frame, and ffmpeg's stream
/// starts at a PES packet's start.
///
/// A track whose packets do not read gets neither.
///
/// Must be called from within a tokio runtime
pub(crate) async fn read_first_packets(tools: &Tools, input: &Path, info: &mut MediaInfo) {
    let program_stream = info.container.format.as_deref() == Some(PROGRAM_STREAM);
    for track in &mut info.tracks {
        let Track::Audio(audio) = track else {
            continue;
        };
        let rate_read = audio.sample_rate.is_some_and(|rate| rate > 0);
        let lpcm = audio.common.codec == BLURAY_LPCM && !rate_read;
        let dts = audio.common.codec == "dts" && program_stream;
        if !lpcm && !dts {
            continue;
        }

        let Some(packets) = unparsed_packets(tools, input, audio.common.index).await else {
            continue;
        };
        if lpcm {
            let header = packets
                .first()
                .and_then(|packet| packet.first_chunk::<HEADER_BYTES>());
            audio.bit_depth = header.and_then(|header| BITS_A_SAMPLE[usize::from(header[3] >> 6)]);
        }
        if dts {
            let start = packets.concat();
            let ahead = (0..start.len()).find(|at| dts_frame_bytes(&start[*at..]).is_some());
            audio.bytes_ahead_of_a_frame = ahead.map(|ahead| ahead as u64);
        }
    }
}

/// The bytes of the first packets of stream `stream` of `input`, as ffprobe
/// gives them with its parser off (`PACKETS_READ`). `None` where they do
/// not read
async fn unparsed_packets(tools: &Tools, input: &Path, stream: u32) -> Option<Vec<Vec<u8>>> {
    #[derive(serde::Deserialize)]
    struct Printed {
        #[serde(default)]
        packets: Vec<PrintedPacket>,
    }

    #[derive(serde::Deserialize)]
    struct PrintedPacket {
        data: Option<String>,
    }

    let stream = stream.to_string();
    let args = [
        "-v",
        "error",
        "-fflags",
        "+noparse+nofillin",
        "-select_streams",
        &stream,
        "-read_intervals",
        PACKETS_READ,
        "-show_entries",
        "packet=data",
        "-show_data",
        "-of",
        "json",
    ];
    let printed = ffprobe::run(tools, &args, input).await.ok()?;
    let printed: Printed = serde_json::from_slice(&printed).ok()?;
    let packets = printed
        .packets
        .into_iter()
        .map(|packet| bytes_of_dump(&packet.data?));

    packets.collect()
}

/// The bytes of a hex dump as ffprobe shows a packet's data. Each line holds
/// an offset, a colon, the bytes in groups of two, two spaces and the bytes
/// as text
fn bytes_of_dump(dump: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(dump.len() / 4);
    for line in dump.lines().filter(|line| !line.is_empty()) {
        let (_, groups) = line.split_once(": ")?;
        let hex: String = groups.split("  ").next()?.split_whitespace().collect();
        for at in (0..hex.len()).step_by(2) {
            bytes.push(u8::from_str_radix(hex.get(at..at + 2)?, 16).ok()?);
        }
    }

    Some(bytes)
}
