use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Error;
use super::ebml::{Header, children, rebuild, write_element};
use super::id::{self, Id};

/// MuxingApp and WritingApp
pub(super) const APP: &str = concat!("remuxkit ", env!("CARGO_PKG_VERSION"));

/// What the copy writes into Info
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InfoFields {
    pub(super) segment_uuid: [u8; 16],
    pub(super) date: SystemTime,
}

impl InfoFields {
    /// A new SegmentUUID, and now
    pub(super) fn new() -> Result<InfoFields, Error> {
        let mut segment_uuid = [0; 16];
        getrandom::fill(&mut segment_uuid).map_err(io::Error::from)?;

        Ok(InfoFields {
            segment_uuid,
            date: SystemTime::now(),
        })
    }

    /// Info with these fields, and remuxkit as MuxingApp and WritingApp. A
    /// missing one is added after the last field
    pub(super) fn write(
        &self,
        out: &mut Vec<u8>,
        header: Header,
        data: &[u8],
    ) -> Result<(), Error> {
        let date = date_utc(self.date).to_be_bytes();
        let fields: [(Id, &[u8]); 4] = [
            (id::SEGMENT_UUID, &self.segment_uuid),
            (id::DATE_UTC, &date),
            (id::MUXING_APP, APP.as_bytes()),
            (id::WRITING_APP, APP.as_bytes()),
        ];
        let present: Vec<Id> = children(data)?.iter().map(|c| c.header.id).collect();

        rebuild(out, header, data, |out, child| {
            match fields.iter().find(|(id, _)| *id == child.header.id) {
                Some((id, value)) => write_element(out, *id, value),
                None => out.extend_from_slice(child.bytes),
            }
            // after the last field
            if child.at + child.bytes.len() == data.len() {
                for (id, value) in fields.iter().filter(|(id, _)| !present.contains(id)) {
                    write_element(out, *id, value);
                }
            }
            Ok(())
        })
    }
}

/// `date` as DateUTC holds it: nanoseconds from 2001-01-01, Matroska's
/// epoch
pub(super) fn date_utc(date: SystemTime) -> i64 {
    let epoch = UNIX_EPOCH + Duration::from_secs(978_307_200);
    match date.duration_since(epoch) {
        Ok(since) => since.as_nanos() as i64,
        Err(before) => -(before.duration().as_nanos() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Element;

    fn written(input: &Element) -> Vec<u8> {
        let fields = InfoFields {
            segment_uuid: [7; 16],
            date: UNIX_EPOCH + Duration::from_secs(2_000_000_000),
        };
        let bytes = input.bytes();
        let header = Header::parse(&bytes).unwrap();
        let mut out = Vec::new();
        fields
            .write(&mut out, header, &bytes[header.len()..])
            .unwrap();
        out
    }

    fn app(id: Id) -> Element {
        Element::Data(id, APP.as_bytes().to_vec())
    }

    #[test]
    fn info_gets_a_new_segment_uuid_date_and_app() {
        let lavf = |id| Element::Data(id, b"Lavf".to_vec());
        let scale = Element::uint(id::TIMESTAMP_SCALE, 1_000_000);
        let input = Element::Checked(
            id::INFO,
            vec![
                lavf(id::MUXING_APP),
                lavf(id::WRITING_APP),
                Element::Data(id::SEGMENT_UUID, vec![1; 16]),
                scale.clone(),
            ],
        );

        // DateUTC was missing, and takes eight bytes: 2033-05-18 03:33:20
        // is 1 021 692 800 s after 2001
        let date = 1_021_692_800_000_000_000i64;
        let expected = Element::Checked(
            id::INFO,
            vec![
                app(id::MUXING_APP),
                app(id::WRITING_APP),
                Element::Data(id::SEGMENT_UUID, vec![7; 16]),
                scale,
                Element::Data(id::DATE_UTC, date.to_be_bytes().to_vec()),
            ],
        );
        assert_eq!(written(&input), expected.bytes());
    }
}
