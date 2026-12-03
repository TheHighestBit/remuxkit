//! A Dolby Vision record made of a stream's first RPU, on the entry of
//! ffmpeg's stream that the plan made it for

use muxkit::ebml::{children, write_element, write_uint};
use muxkit::{BlockAdditionMapping, TrackEntry, id};

use super::piped_record::with_made_record;

/// An entry of HEVC as ffmpeg writes one of a transport stream that
/// declares no record
fn hevc_entry() -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_element(&mut data, id::CODEC_ID, b"V_MPEGH/ISO/HEVC");
    write_element(&mut data, id::CODEC_PRIVATE, &[1, 2, 3]);

    TrackEntry::from_source(&data).unwrap()
}

fn made_record() -> BlockAdditionMapping {
    BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: u32::from_be_bytes(*b"dvvC").into(),
        extra_data: vec![1, 0, 0x10, 0x0D, 0x20],
    }
}

/// Each BlockAdditionMapping is a child of the TrackEntry (RFC 9559,
/// 5.1.4.1.17)
#[test]
fn the_record_made_for_a_stream_goes_into_its_entry() {
    let mut entry = hevc_entry();

    with_made_record(&mut entry, &[(3, made_record())], 3);

    let fields = children(entry.data()).unwrap();
    let ids: Vec<id::Id> = fields.iter().map(|field| field.header.id).collect();
    assert_eq!(
        ids,
        [
            id::TRACK_NUMBER,
            id::CODEC_ID,
            id::CODEC_PRIVATE,
            id::BLOCK_ADDITION_MAPPING,
        ]
    );
    let mut mapped = Vec::new();
    made_record().write(&mut mapped);
    assert_eq!(fields[3].bytes, mapped);
}

#[test]
fn the_entry_of_another_stream_stays_as_ffmpeg_wrote_it() {
    let mut entry = hevc_entry();

    with_made_record(&mut entry, &[(3, made_record())], 0);

    assert_eq!(entry.data(), hevc_entry().data());
}
