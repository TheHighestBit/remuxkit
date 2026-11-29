use std::io::{self, Seek, SeekFrom, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::ebml::{Header, Rebuilt, children, rebuild_to_end, write_element};
use super::id::{self, Id};
use super::{Edit, Error};

/// What the copy writes into Info
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InfoFields {
    pub(super) segment_uuid: [u8; 16],
    pub(super) date: SystemTime,
    pub(super) title: Edit<String>,
    /// MuxingApp and WritingApp
    pub(super) app: String,
}

impl InfoFields {
    /// A new SegmentUUID, now, and `app` as the writer
    pub(super) fn new(app: &str) -> Result<InfoFields, Error> {
        let mut segment_uuid = [0; 16];
        getrandom::fill(&mut segment_uuid).map_err(io::Error::from)?;

        Ok(InfoFields {
            segment_uuid,
            date: SystemTime::now(),
            title: Edit::Keep,
            app: app.to_owned(),
        })
    }

    /// Info with these fields, and the app as MuxingApp and WritingApp. A
    /// missing one is added after the last field. `duration` replaces the
    /// source's Duration as an eight-byte float, in ticks. A source without
    /// a Duration gets none
    pub(super) fn write(
        &self,
        out: &mut Vec<u8>,
        header: Header,
        data: &[u8],
        duration: Option<f64>,
    ) -> Result<(), Error> {
        let date = date_utc(self.date).to_be_bytes();
        let mut fields: Vec<(Id, &[u8])> = vec![
            (id::SEGMENT_UUID, &self.segment_uuid),
            (id::DATE_UTC, &date),
            (id::MUXING_APP, self.app.as_bytes()),
            (id::WRITING_APP, self.app.as_bytes()),
        ];
        if let Edit::Set(title) = &self.title {
            fields.push((id::TITLE, title.as_bytes()));
        }
        let duration = duration.map(f64::to_be_bytes);
        let present: Vec<Id> = children(data)?.iter().map(|c| c.header.id).collect();

        let mut body = Vec::new();
        let header = rebuild_to_end(&mut body, header, data, |out, rebuilt| {
            let Rebuilt::Child(child) = rebuilt else {
                for (id, value) in fields.iter().filter(|(id, _)| !present.contains(id)) {
                    write_element(out, *id, value);
                }
                return Ok(());
            };

            match (child.header.id, &duration) {
                (id::TITLE, _) if self.title == Edit::Clear => {}
                (id::DURATION, Some(duration)) => write_element(out, id::DURATION, duration),
                (field_id, _) => match fields.iter().find(|(id, _)| *id == field_id) {
                    Some((id, value)) => write_element(out, *id, value),
                    None => out.extend_from_slice(child.bytes),
                },
            }
            Ok(())
        })?;
        header.write(out);
        out.extend(body);

        Ok(())
    }
}

/// Info as the copy first wrote it. It is written again at the end, into
/// the same bytes, with the Duration of the output's blocks
#[derive(Debug)]
pub(super) struct InfoWritten {
    /// The source's Info
    pub(super) header: Header,
    pub(super) data: Vec<u8>,
    /// Where the element starts in the output
    pub(super) at: u64,
    pub(super) length: usize,
    /// The source's Duration, in ticks
    pub(super) duration: Option<f64>,
}

impl InfoWritten {
    /// Writes Info again into `output`, with `fields` and the Duration of
    /// `span`. Info stays as it is when the source has no Duration or no
    /// block was counted
    pub(super) fn write_again(
        &self,
        output: &mut (impl Write + Seek),
        fields: &InfoFields,
        span: &BlockSpan,
        timestamp_scale: u64,
    ) -> Result<(), Error> {
        let (Some(_), Some(ticks)) = (self.duration, span.ticks(timestamp_scale)) else {
            return Ok(());
        };

        let mut bytes = Vec::new();
        fields.write(&mut bytes, self.header, &self.data, Some(ticks))?;
        if bytes.len() != self.length {
            return Err(Error::Format(format!(
                "Info with the Duration takes {} bytes, not the {} written first",
                bytes.len(),
                self.length
            )));
        }

        output.seek(SeekFrom::Start(self.at))?;
        output.write_all(&bytes)?;

        Ok(())
    }
}

/// When the Segment's blocks start and end, as mkvmerge counts them for the
/// Duration
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BlockSpan {
    /// The earliest block time
    start: Option<Duration>,
    /// The latest block time plus its duration
    end: Duration,
}

impl BlockSpan {
    /// A block at `time`, lasting `lasts`. A block of unknown duration
    /// lasts zero
    pub(super) fn add(&mut self, time: Duration, lasts: Duration) {
        let Some(end) = time.checked_add(lasts) else {
            return;
        };

        self.start = Some(self.start.map_or(time, |start| start.min(time)));
        self.end = self.end.max(end);
    }

    /// Holds the Segment to last until `end` at the least, once a block is
    /// added
    pub(super) fn reach(&mut self, end: Duration) {
        if self.start.is_some() {
            self.end = self.end.max(end);
        }
    }

    /// From the earliest block's time to the latest block's end. `None`
    /// before a block is added
    pub(super) fn lasts(&self) -> Option<Duration> {
        Some(self.end.saturating_sub(self.start?))
    }

    /// From the earliest block's time to the latest block's end, in ticks
    /// of `timestamp_scale` nanoseconds, rounded. `None` before a block is
    /// added
    pub(super) fn ticks(&self, timestamp_scale: u64) -> Option<f64> {
        let lasts = self.end.saturating_sub(self.start?);

        Some((lasts.as_nanos() as f64 / timestamp_scale.max(1) as f64).round())
    }
}

/// The Duration of Info's `data`, in ticks. `None` when Info has none
pub(super) fn duration(data: &[u8]) -> Result<Option<f64>, Error> {
    let Some(field) = children(data)?
        .into_iter()
        .find(|c| c.header.id == id::DURATION)
    else {
        return Ok(None);
    };

    // a float of no bytes is 0
    match field.data.len() {
        0 => Ok(Some(0.0)),
        4 => Ok(Some(
            f32::from_be_bytes(field.data.try_into().expect("four bytes")).into(),
        )),
        8 => Ok(Some(f64::from_be_bytes(
            field.data.try_into().expect("eight bytes"),
        ))),
        length => Err(Error::Format(format!(
            "Info's Duration takes {length} bytes, not 0, 4 or 8"
        ))),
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
    use crate::TEST_APP;
    use crate::testing::Element;

    fn written(input: &Element) -> Vec<u8> {
        written_with(input, Edit::Keep, None)
    }

    fn written_with(input: &Element, title: Edit<String>, duration: Option<f64>) -> Vec<u8> {
        let fields = InfoFields {
            segment_uuid: [7; 16],
            date: UNIX_EPOCH + Duration::from_secs(2_000_000_000),
            title,
            app: TEST_APP.to_owned(),
        };
        let bytes = input.bytes();
        let header = Header::parse(&bytes).unwrap();
        let mut out = Vec::new();
        let data = &bytes[header.len()..];
        fields.write(&mut out, header, data, duration).unwrap();
        out
    }

    fn app(id: Id) -> Element {
        Element::Data(id, TEST_APP.as_bytes().to_vec())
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

    #[test]
    fn the_title_is_set_or_removed_and_the_duration_written_anew() {
        let scale = Element::uint(id::TIMESTAMP_SCALE, 1_000_000);
        let title = |title: &str| Element::Data(id::TITLE, title.as_bytes().to_vec());
        let short = Element::Data(id::DURATION, 1500f32.to_be_bytes().to_vec());
        let input = Element::Master(id::INFO, vec![scale.clone(), title("Old"), short]);
        let fields = |written: Vec<u8>| -> Vec<(Id, Vec<u8>)> {
            let header = Header::parse(&written).unwrap();
            let fields = children(&written[header.len()..]).unwrap();
            let edited = [id::TIMESTAMP_SCALE, id::TITLE, id::DURATION];
            (fields.into_iter())
                .filter(|f| edited.contains(&f.header.id))
                .map(|f| (f.header.id, f.data.to_vec()))
                .collect()
        };

        let set = written_with(&input, Edit::Set("New".to_owned()), Some(2000.0));
        let eight = 2000f64.to_be_bytes().to_vec();
        assert_eq!(
            fields(set),
            [
                (id::TIMESTAMP_SCALE, vec![0x0F, 0x42, 0x40]),
                (id::TITLE, b"New".to_vec()),
                (id::DURATION, eight.clone())
            ]
        );

        let removed = written_with(&input, Edit::Clear, Some(2000.0));
        assert_eq!(
            fields(removed),
            [
                (id::TIMESTAMP_SCALE, vec![0x0F, 0x42, 0x40]),
                (id::DURATION, eight)
            ]
        );

        // a source without a title gets one, and one without a Duration
        // gets none
        let bare = Element::Master(id::INFO, vec![scale]);
        let added = written_with(&bare, Edit::Set("New".to_owned()), Some(2000.0));
        assert_eq!(
            fields(added),
            [
                (id::TIMESTAMP_SCALE, vec![0x0F, 0x42, 0x40]),
                (id::TITLE, b"New".to_vec())
            ]
        );

        // a four-byte Duration reads as well as an eight-byte one
        let bytes = input.bytes();
        let data = &bytes[Header::parse(&bytes).unwrap().len()..];
        assert_eq!(duration(data).unwrap(), Some(1500.0));
    }

    #[test]
    fn a_block_without_a_duration_ends_at_its_own_time() {
        let mut span = BlockSpan::default();
        assert_eq!(span.ticks(1_000_000), None);

        span.add(Duration::from_millis(500), Duration::ZERO);
        span.add(Duration::from_millis(5900), Duration::ZERO);
        span.add(Duration::from_millis(1000), Duration::from_millis(2000));
        assert_eq!(span.ticks(1_000_000), Some(5400.0));

        // a duration past the end of time is left out
        span.add(Duration::from_millis(6000), Duration::MAX);
        assert_eq!(span.ticks(1_000_000), Some(5400.0));
    }

    #[test]
    fn a_duration_of_no_bytes_is_zero() {
        let info = Element::Master(id::INFO, vec![Element::Data(id::DURATION, Vec::new())]);
        let bytes = info.bytes();
        let data = &bytes[Header::parse(&bytes).unwrap().len()..];
        assert_eq!(duration(data).unwrap(), Some(0.0));
    }
}
