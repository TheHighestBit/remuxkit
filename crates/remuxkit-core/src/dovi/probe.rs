use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use hevc_parser::HevcParser;
use hevc_parser::hevc::{
    NAL_AUD, NAL_PPS, NAL_SEI_PREFIX, NAL_SPS, NAL_UNSPEC62, NAL_UNSPEC63, NAL_VPS, NALUnit,
};
use hevc_parser::io::IoProcessor;

use super::convert::{self, Counted};
use super::matroska::Source;
use super::{CHUNK, Nal, StreamFormat, rpu_info};
use crate::probe::RpuInfo;

/// How far into a bare stream the first access unit is looked for
const LIMIT: usize = 64 << 20;

/// The first RPU of the stream, out of its first access unit. Its
/// `el_units` says whether that access unit holds NAL units of the
/// enhancement layer. Its `rpus_in_access_unit` counts the access unit's
/// RPUs. `None` when there is no RPU, or the file cannot be read
pub(crate) fn first_rpu(input: &Path, format: StreamFormat, track: Option<u64>) -> Option<RpuInfo> {
    match format {
        StreamFormat::Raw => raw(input),
        StreamFormat::Matroska => {
            let mut source = Source::open(input, track).ok()?;
            let block = source.next().ok()??;
            let rpus = || (block.nals.iter().copied()).filter(|&nal| is_rpu(nal));
            let rpu = rpus().find_map(rpu_info)?;
            let el_units = block.nals.iter().copied().any(is_el_unit);
            let rpus = rpus().count();

            Some(RpuInfo {
                el_units,
                rpus_in_access_unit: u8::try_from(rpus).unwrap_or(u8::MAX),
                ..rpu
            })
        }
    }
}

fn is_rpu(nal: Nal) -> bool {
    nal.first().is_some_and(|b| b >> 1 == NAL_UNSPEC62)
}

/// Whether `nal` is a unit of the enhancement layer, wrapped in NAL type 63
fn is_el_unit(nal: Nal) -> bool {
    nal.first().is_some_and(|b| b >> 1 == NAL_UNSPEC63)
}

fn raw(input: &Path) -> Option<RpuInfo> {
    let file = File::open(input).ok()?;
    let mut reader = Counted::new(BufReader::with_capacity(CHUNK, file));
    let mut finder = Finder {
        input: input.to_owned(),
        slices: 0,
        bytes: 0,
        rpu: None,
        el_units: false,
        rpus: 0,
    };
    // the finder stops the read with an error at the end of the first
    // access unit
    let _ = convert::split(&mut reader, &mut finder, false);
    let (el_units, rpus) = (finder.el_units, finder.rpus);

    finder.rpu.map(|rpu| RpuInfo {
        el_units,
        rpus_in_access_unit: rpus,
        ..rpu
    })
}

/// Reads the first access unit of a bare stream for its RPU and its
/// enhancement layer's NAL units. It stops at the end of that access unit
struct Finder {
    input: PathBuf,
    slices: u32,
    bytes: usize,
    /// The first RPU of the access unit
    rpu: Option<RpuInfo>,
    /// Whether the access unit holds NAL units of the enhancement layer
    el_units: bool,
    /// How many RPUs the access unit holds
    rpus: u8,
}

impl IoProcessor for Finder {
    fn input(&self) -> &PathBuf {
        &self.input
    }

    fn update_progress(&mut self, _delta: u64) {}

    fn process_nals(
        &mut self,
        _parser: &HevcParser,
        nals: &[NALUnit],
        chunk: &[u8],
    ) -> anyhow::Result<()> {
        for nal in nals {
            let data = &chunk[nal.start..nal.end];
            let Some(&first) = data.first() else {
                continue;
            };
            let kind = first >> 1;
            // a slice after a slice with the first-slice flag set, or any
            // leading NAL of an access unit: the first one is over
            let next_unit = self.slices > 0
                && ((NALUnit::is_type_slice(kind) && data.get(2).is_some_and(|b| b & 0x80 != 0))
                    || matches!(kind, NAL_AUD | NAL_VPS | NAL_SPS | NAL_PPS | NAL_SEI_PREFIX));
            if next_unit {
                anyhow::bail!("done");
            }

            match kind {
                NAL_UNSPEC62 => {
                    self.rpus = self.rpus.saturating_add(1);
                    if self.rpu.is_none() {
                        self.rpu = rpu_info(data);
                    }
                }
                NAL_UNSPEC63 => self.el_units = true,
                _ if NALUnit::is_type_slice(kind) => self.slices += 1,
                _ => {}
            }
        }
        self.bytes += chunk.len();
        if self.bytes > LIMIT {
            anyhow::bail!("done");
        }
        Ok(())
    }

    fn finalize(&mut self, _parser: &HevcParser) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Enhancement;
    use crate::testing::{annex_b, matroska_hevc, rpu_nal};

    const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
    const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];

    #[test]
    fn the_first_rpu_of_a_bare_stream_is_read_and_a_stream_without_one_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let rpu = rpu_nal("transformers");

        let with = write("dv.hevc", &annex_b(&[IDR, &rpu, EL, TRAIL, &rpu, EL]));
        let info = first_rpu(&with, StreamFormat::Raw, None).unwrap();
        assert_eq!(
            (info.profile, info.enhancement, info.el_units),
            (7, Some(Enhancement::Fel), true)
        );

        // the EL's units count anywhere in the first access unit, and only
        // there
        let el_units = |name, nals: &[Nal]| {
            let path = write(name, &annex_b(nals));
            first_rpu(&path, StreamFormat::Raw, None).map(|info| info.el_units)
        };
        assert_eq!(
            el_units("el-first.hevc", &[IDR, EL, &rpu, TRAIL]),
            Some(true)
        );
        assert_eq!(
            el_units("no-el.hevc", &[IDR, &rpu, TRAIL, &rpu]),
            Some(false)
        );
        assert_eq!(
            el_units("late-el.hevc", &[IDR, &rpu, TRAIL, EL]),
            Some(false)
        );

        // two access units without an RPU, then one: the search ends
        // with the first unit
        let late = write("late.hevc", &annex_b(&[IDR, &[0x26, 0x01, 0x80], &rpu]));
        assert_eq!(first_rpu(&late, StreamFormat::Raw, None), None);
        let plain = write("plain.hevc", &annex_b(&[IDR, TRAIL, TRAIL]));
        assert_eq!(first_rpu(&plain, StreamFormat::Raw, None), None);
        assert_eq!(
            first_rpu(&write("empty.hevc", b""), StreamFormat::Raw, None),
            None
        );
        assert_eq!(
            first_rpu(&dir.path().join("none.hevc"), StreamFormat::Raw, None),
            None
        );
        // a start code with no NAL behind it: no panic, no RPU
        let empty_unit = write("empty-unit.hevc", &annex_b(&[&[], IDR, &rpu]));
        assert_eq!(first_rpu(&empty_unit, StreamFormat::Raw, None), None);
        assert_eq!(first_rpu(&plain, StreamFormat::Matroska, None), None);
    }

    #[test]
    fn the_first_rpu_of_a_matroska_track_is_read_out_of_its_first_block() {
        let dir = tempfile::tempdir().unwrap();
        let rpu = rpu_nal("transformers");
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska_hevc(&[], &[&[IDR, &rpu, EL], &[TRAIL]])).unwrap();
        let profile = |track| first_rpu(&path, StreamFormat::Matroska, track).map(|r| r.profile);
        assert_eq!(profile(Some(1)), Some(7));
        assert_eq!(profile(None), Some(7));
        assert_eq!(profile(Some(2)), None);

        // the EL's units count anywhere in the first block, and only there
        let el_units = |blocks: &[&[Nal]]| {
            std::fs::write(&path, matroska_hevc(&[], blocks)).unwrap();
            first_rpu(&path, StreamFormat::Matroska, None).map(|info| info.el_units)
        };
        assert_eq!(el_units(&[&[IDR, &rpu, EL], &[TRAIL]]), Some(true));
        assert_eq!(el_units(&[&[IDR, EL, &rpu], &[TRAIL]]), Some(true));
        assert_eq!(el_units(&[&[IDR, &rpu], &[TRAIL, EL]]), Some(false));

        // the search ends with the first block
        std::fs::write(&path, matroska_hevc(&[], &[&[IDR], &[TRAIL, &rpu]])).unwrap();
        assert_eq!(profile(None), None);
    }
}
