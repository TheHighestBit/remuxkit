use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use super::Error;
use super::ebml::{Header, children, rebuild, write_element};
use super::id::{self, Id};

/// MuxingApp and WritingApp
pub(super) const APP: &str = concat!("remuxkit ", env!("CARGO_PKG_VERSION"));

/// 2001-01-01, Matroska's epoch, in seconds from the Unix epoch
const EPOCH: i64 = 978_307_200;

/// What the copy writes into Info
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InfoFields {
    pub(super) segment_uuid: [u8; 16],
    /// Nanoseconds from Matroska's epoch
    pub(super) date: i64,
}

impl InfoFields {
    /// A new SegmentUUID, and now
    pub(super) fn new() -> Result<InfoFields, Error> {
        let mut segment_uuid = [0; 16];
        getrandom::fill(&mut segment_uuid).map_err(io::Error::from)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();

        Ok(InfoFields {
            segment_uuid,
            date: now.as_nanos() as i64 - EPOCH * 1_000_000_000,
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
        let date = self.date.to_be_bytes();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Element;

    const FIELDS: InfoFields = InfoFields {
        segment_uuid: [7; 16],
        date: 1 << 60,
    };

    fn written(input: &Element) -> Vec<u8> {
        let bytes = input.bytes();
        let header = Header::parse(&bytes).unwrap();
        let mut out = Vec::new();
        FIELDS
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

        // DateUTC was missing, and takes eight bytes
        let expected = Element::Checked(
            id::INFO,
            vec![
                app(id::MUXING_APP),
                app(id::WRITING_APP),
                Element::Data(id::SEGMENT_UUID, vec![7; 16]),
                scale,
                Element::Data(id::DATE_UTC, (1i64 << 60).to_be_bytes().to_vec()),
            ],
        );
        assert_eq!(written(&input), expected.bytes());
    }

    #[test]
    fn now_counts_from_2001() {
        let fields = InfoFields::new().unwrap();
        let years = fields.date / 1_000_000_000 / 86_400 / 365;
        assert!((25..100).contains(&years), "{years} years after 2001");
        assert_ne!(fields.segment_uuid, InfoFields::new().unwrap().segment_uuid);
    }
}
