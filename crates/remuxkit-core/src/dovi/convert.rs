use hevc_parser::hevc::{NAL_SEI_PREFIX, NAL_UNSPEC62, NAL_UNSPEC63, NALUnit};

use super::display_order::Placed;
use super::extract::{Extracts, Repeated};
use super::inject::Injection;
use super::obu::{self, DynamicMetadata, MetadataEdit, ParsedObu, SequenceHeader, UnitEdits};
use super::rpu::{Edits, PictureChange};
use super::sei::{self, Sei};
use super::writer::UnitWriter;
use super::{Failure, Nal, T35, T35Buf, TemporalUnit, t35};
use crate::spec::{DolbyVision, DvTarget, Hdr10Plus};

/// One pass over the units of a stream, writing what the intents make of
/// each. An HEVC access unit comes NAL unit by NAL unit, and an AV1
/// temporal unit whole
pub(crate) struct Pass<W: UnitWriter> {
    out: W,
    /// The RPU edits. `None` copies the RPU as it is
    edits: Option<Edits>,
    /// The track's RPUs are dropped. Either because DV is removed, or
    /// because a new set of RPUs is written instead.
    drop_rpu: bool,
    keep_el: bool,
    drop_hdr10plus: bool,
    /// An RPU went out since the last slice. A second one is the
    /// duplicate dovi_tool drops
    rpu_pending: bool,
    rpus: u64,
    duplicates: u64,
    /// SEI prefix NALs the drop could not read, kept as they were
    unread_seis: u64,
    /// The metadata kept for files, when the conversion writes any
    extracts: Option<Extracts>,
    /// The metadata files written in place of the track's
    injection: Option<Injection>,
    /// The decode number of the unit the pass reads: the access unit the
    /// NAL units belong to, or the AV1 temporal unit
    decoded: u64,
    /// The AV1 units the pass made longer in a stream that signals a
    /// decoder model
    grown_under_decoder_model: u64,
    /// Whether the pass writes each AV1 unit as it is, unread
    copies_units: bool,
}

/// What the pass counted
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) rpus: u64,
    pub(crate) duplicates: u64,
    pub(crate) unread_seis: u64,
    /// The frames of the metadata files that repeat the frame before them
    pub(crate) repeated: Repeated,
    /// The AV1 units the pass made longer in a stream that signals a
    /// decoder model. The model counts the bytes they gained (AV1 E.2)
    pub(crate) grown_under_decoder_model: u64,
    /// What the read of a Matroska file met and went on from
    pub(crate) read_warnings: Vec<String>,
}

impl<W: UnitWriter> Pass<W> {
    pub(crate) fn new(
        out: W,
        dolby_vision: Option<&DolbyVision>,
        hdr10plus: Option<&Hdr10Plus>,
    ) -> Pass<W> {
        Pass {
            out,
            edits: dolby_vision.and_then(Edits::of),
            drop_rpu: dolby_vision.is_some_and(|dv| dv.target == DvTarget::Removed),
            keep_el: dolby_vision
                .is_none_or(|dv| matches!(dv.target, DvTarget::Keep | DvTarget::Mel)),
            drop_hdr10plus: hdr10plus == Some(&Hdr10Plus::Drop),
            rpu_pending: false,
            rpus: 0,
            duplicates: 0,
            unread_seis: 0,
            extracts: None,
            injection: None,
            decoded: 0,
            grown_under_decoder_model: 0,
            copies_units: false,
        }
    }

    /// The pass with the metadata files it keeps
    pub(crate) fn extracting(mut self, extracts: Option<Extracts>) -> Pass<W> {
        self.extracts = extracts;
        self
    }

    /// The pass with the metadata files it writes. An RPU file drops the
    /// track's own RPUs and enhancement layer. An HDR10+ file drops the
    /// track's own HDR10+ messages
    pub(crate) fn injecting(mut self, injection: Option<Injection>) -> Pass<W> {
        if let Some(injection) = &injection {
            if injection.writes_rpus() {
                self.drop_rpu = true;
                self.keep_el = false;
            }

            if injection.writes_hdr10plus() {
                self.drop_hdr10plus = true;
            }
        }

        self.injection = injection;
        self
    }

    /// The pass with the L5 offsets of the RPUs it writes moved into the
    /// picture an encode makes. `picture` says what the encode does to the
    /// picture
    pub(crate) fn moving_active_area(mut self, picture: PictureChange) -> Pass<W> {
        self.edits = Edits::moving_active_area(self.edits, picture);
        self
    }

    /// The pass writing each AV1 unit as it is, unread, when `copies`. A
    /// unit it would refuse, such as one of a scalable stream, then goes
    /// through. It counts no RPU
    pub(crate) fn copying_units_if(mut self, copies: bool) -> Pass<W> {
        self.copies_units = copies;
        self
    }

    /// The pass with the mapping of every RPU it writes removed when
    /// `baked`. A baked picture is already mapped
    pub(crate) fn removing_every_mapping_if(mut self, baked: bool) -> Pass<W> {
        if baked {
            self.edits = Some(Edits::removing_every_mapping(self.edits));
        }

        self
    }

    /// The writer, for a driver that takes what was written as the pass goes
    pub(crate) fn writer(&mut self) -> &mut W {
        &mut self.out
    }

    /// Whether the pass writes the metadata of files into the frames
    pub(crate) fn takes_metadata_files(&self) -> bool {
        self.injection.is_some()
    }

    /// The metadata files the pass writes into the frames
    pub(crate) fn injection(&self) -> Option<&Injection> {
        self.injection.as_ref()
    }

    /// Whether the pass needs each access unit's display number. It does to
    /// keep metadata for files and to write metadata files. Its driver then
    /// tells it each access unit and where the unit is shown
    pub(crate) fn needs_display_order(&self) -> bool {
        self.extracts.is_some() || self.injection.is_some()
    }

    /// Starts access unit `decoded`: the NAL units that follow belong to it.
    /// While metadata files are written, the unit waits for its metadata and
    /// goes to the writer once that is known
    pub(crate) fn begin_unit(&mut self, decoded: u64) -> Result<(), Failure> {
        self.decoded = decoded;
        match self.injection {
            Some(_) => Ok(()),
            None => self.out.begin_unit(decoded),
        }
    }

    /// Access unit `decoded` goes out as its source has it. The driver
    /// tells the writer so. The unit's NAL units still come to the pass,
    /// which counts the unit. The unit takes the entries of its place in
    /// the metadata files written into the frames, so no other unit takes
    /// them. The metadata files written out of the frames take its metadata
    /// from its NAL units
    pub(crate) fn keep_unit_as_source(&mut self, decoded: u64) -> Result<(), Failure> {
        if let Some(extracts) = &mut self.extracts {
            extracts.keep_as_source(decoded);
        }

        match &mut self.injection {
            Some(injection) => injection.keep_as_source(decoded),
            None => Ok(()),
        }
    }

    /// The first access unit that goes out as its source has it and whose
    /// NAL units lack the metadata of a file written out of the frames, and
    /// what the unit lacks
    pub(crate) fn unit_kept_as_source_without_metadata(&self) -> Option<(u64, &'static str)> {
        (self.extracts.as_ref()).and_then(Extracts::unit_kept_as_source_without_metadata)
    }

    /// The access unit begun last has all its NAL units
    pub(crate) fn end_unit(&mut self) -> Result<(), Failure> {
        match self.injection {
            Some(_) => Ok(()),
            None => self.out.end_unit(),
        }
    }

    /// Where access units are shown, as the driver learns it. The units
    /// whose metadata from the files is now known go out
    pub(crate) fn placed(&mut self, placed: Vec<Placed>) -> Result<(), Failure> {
        if let Some(injection) = &mut self.injection {
            injection.placed(&placed)?;
        }
        if let Some(extracts) = &mut self.extracts {
            extracts.placed(placed);
        }

        self.release()
    }

    /// One NAL unit without its start code
    pub(crate) fn nal(&mut self, data: Nal) -> Result<(), Failure> {
        let Some(&first) = data.first() else {
            return Ok(());
        };
        match first >> 1 {
            NAL_UNSPEC63 if !self.keep_el => return Ok(()),
            NAL_UNSPEC62 => {
                self.rpus += 1;
                if self.drop_rpu {
                    return Ok(());
                }
                if self.rpu_pending {
                    self.duplicates += 1;
                    return Ok(());
                }
                self.rpu_pending = true;
                let rewritten = self
                    .edits
                    .as_ref()
                    .map(|edits| edits.rewrite(data))
                    .transpose()
                    .map_err(Failure::Stream)?;
                let written = rewritten.as_deref().unwrap_or(data);
                if let Some(extracts) = &mut self.extracts {
                    extracts.rpu(self.decoded, written);
                }

                return self.write(written);
            }
            NAL_SEI_PREFIX if self.drop_hdr10plus => match sei::without_hdr10plus(data) {
                Sei::Kept => {}
                Sei::Unread => self.unread_seis += 1,
                Sei::Dropped => return Ok(()),
                Sei::Trimmed(trimmed) => return self.write(&trimmed),
            },
            NAL_SEI_PREFIX => {
                if let Some(extracts) = &mut self.extracts {
                    extracts.sei(self.decoded, data)?;
                }
            }
            kind if NALUnit::is_type_slice(kind) => self.rpu_pending = false,
            _ => {}
        }

        self.write(data)
    }

    /// Writes a NAL unit out. While metadata files are written, the NAL
    /// unit goes to its access unit, which waits for its metadata
    fn write(&mut self, data: Nal) -> Result<(), Failure> {
        if let Some(injection) = &mut self.injection {
            return injection.nal(self.decoded, data);
        }

        self.out.nal(data)
    }

    /// One AV1 temporal unit, whole, as unit `decoded`. `sequence` is the
    /// sequence header in force before it, and becomes the one in force
    /// after it. A temporal unit is its own display frame. So the pass
    /// places the unit itself, and writes it at once. The driver of an AV1
    /// track calls this alone, never `placed`.
    ///
    /// The unit's first RPU is its own. Any other RPU in it is a duplicate,
    /// counted and dropped. An RPU is read as an RPU NAL only when it is
    /// edited or goes into the RPU file. HDR10+ is read as the payload of
    /// an SEI message. A rewritten RPU, and the metadata files' RPU and
    /// HDR10+, go right before the shown frame, HDR10+ first. Every other
    /// OBU stays where it was. Fails on a unit without one shown frame, on
    /// a unit of a scalable stream, and on metadata that cannot be read.
    /// Fails on an RPU it writes that is longer than the writer's
    /// `av1_rpu_size` allows. The failure names the frame. A pass that
    /// copies its units writes each one as it is (`copying_units_if`)
    pub(crate) fn temporal_unit(
        &mut self,
        decoded: u64,
        unit: TemporalUnit,
        sequence: &mut SequenceHeader,
    ) -> Result<(), Failure> {
        self.decoded = decoded;
        if self.copies_units {
            return self.out.temporal_unit(decoded, unit);
        }

        let in_frame = |reason: String| frame_failure(decoded, &reason);
        let obus = obu::obus(unit).map_err(in_frame)?;
        *sequence = sequence.in_force_after(&obus).map_err(in_frame)?;
        let Some(shown) = obu::shown_frame_if_any(&obus, *sequence).map_err(in_frame)? else {
            return Err(self.no_shown_frame_failure());
        };
        let metadata = (obus.iter())
            .map(ParsedObu::dynamic_metadata)
            .collect::<Result<Vec<_>, _>>()
            .map_err(in_frame)?;
        let (file_rpu, file_hdr10plus) = self.av1_metadata_from_files(decoded)?;

        let mut found_rpus = (metadata.iter().enumerate()).filter_map(|(at, found)| match found {
            Some(DynamicMetadata::Rpu(t35)) => Some((at, *t35)),
            _ => None,
        });
        let own_rpu = found_rpus.next();
        let duplicates = found_rpus.count() as u64;
        self.rpus += u64::from(own_rpu.is_some()) + duplicates;
        let rewritten_rpu = match own_rpu {
            Some((_, t35)) if !self.drop_rpu => {
                self.duplicates += duplicates;
                self.rewritten_av1_rpu(t35)?
            }
            _ => None,
        };
        // libdav1d hands the shown frame every T.35 payload since the last
        // shown frame, those before the frames it hides too. Written HDR10+
        // comes first. So an RPU kept before the shown frame's own metadata
        // is written again after it
        let before_frame_metadata = |at| at < obu::shown_frame_metadata_start(&obus, shown);
        let own_rpu_edit = match (own_rpu, &rewritten_rpu) {
            (None, _) => MetadataEdit::Keep,
            (Some(_), _) if self.drop_rpu => MetadataEdit::Drop,
            (Some(_), Some(rewritten)) => MetadataEdit::Write(rewritten),
            // the duplicates go, and the unit's own RPU goes alone
            (Some((_, t35)), None) if duplicates > 0 => MetadataEdit::Write(t35),
            (Some((at, t35)), None) if file_hdr10plus.is_some() && before_frame_metadata(at) => {
                MetadataEdit::Write(t35)
            }
            (Some(_), None) => MetadataEdit::Keep,
        };

        let own_hdr10plus_edit = self.own_av1_hdr10plus_edit(decoded, &metadata)?;
        let edits = UnitEdits {
            rpu: (file_rpu.as_deref()).map_or(own_rpu_edit, MetadataEdit::Write),
            hdr10plus: (file_hdr10plus.as_deref()).map_or(own_hdr10plus_edit, MetadataEdit::Write),
        };
        let unchanged = edits.rpu == MetadataEdit::Keep && edits.hdr10plus == MetadataEdit::Keep;
        let edited = (!unchanged).then(|| obu::edited_obus(&obus, &metadata, shown, edits));
        let written = edited.as_deref().unwrap_or(unit);
        if sequence.decoder_model_info_present && written.len() > unit.len() {
            self.grown_under_decoder_model += 1;
        }

        if let Some(extracts) = &mut self.extracts {
            extracts.placed(vec![Placed {
                decoded,
                display: decoded,
            }]);
        }

        self.out.temporal_unit(decoded, written)
    }

    /// The metadata files' RPU and HDR10+ for the AV1 unit `decoded`, as
    /// T.35 payloads. The unit is its own display frame. The RPU takes the
    /// pass's edits. Both go into the pass's own metadata files as they are
    /// written. `None` for a kind no file writes
    fn av1_metadata_from_files(
        &mut self,
        decoded: u64,
    ) -> Result<(Option<T35Buf>, Option<T35Buf>), Failure> {
        let Some(injection) = &mut self.injection else {
            return Ok((None, None));
        };
        let (rpu, hdr10plus) = injection.temporal_unit_metadata(decoded)?;
        let rpu = match (&self.edits, rpu) {
            (Some(edits), Some(rpu)) => {
                let in_file = |e| Failure::Stream(format!("RPU {decoded} of the RPU file: {e}"));
                Some(edits.rewrite(&rpu).map_err(in_file)?)
            }
            (_, rpu) => rpu,
        };
        if let Some(extracts) = &mut self.extracts {
            if let Some(sei) = &hdr10plus {
                extracts.sei(decoded, sei)?;
            }

            if let Some(rpu) = &rpu {
                extracts.rpu(decoded, rpu);
            }
        }

        let rpu_size = self.out.av1_rpu_size();
        t35::from_rpu_and_hdr10plus_sei(rpu.as_deref(), hdr10plus.as_deref(), rpu_size)
            .map_err(|reason| frame_failure(decoded, &reason))
    }

    /// The AV1 unit's own RPU `t35` with the pass's edits made, as a T.35
    /// payload. `None` when the RPU stays as it is. The RPU is read as an
    /// RPU NAL only when it is edited or goes into the RPU file
    fn rewritten_av1_rpu(&mut self, t35: T35) -> Result<Option<T35Buf>, Failure> {
        let extracted = (self.extracts.as_ref()).is_some_and(Extracts::writes_rpu_file);
        if self.edits.is_none() && !extracted {
            return Ok(None);
        }

        let decoded = self.decoded;
        let in_frame = |reason: String| frame_failure(decoded, &reason);
        let nal =
            t35::to_rpu_nal(t35).map_err(|e| in_frame(format!("its RPU cannot be read: {e}")))?;
        let edited = (self.edits.as_ref())
            .map(|edits| edits.rewrite(&nal))
            .transpose()
            .map_err(|e| in_frame(format!("its RPU cannot be edited: {e}")))?;
        if let Some(extracts) = &mut self.extracts {
            extracts.rpu(decoded, edited.as_deref().unwrap_or(&nal));
        }

        let rpu_size = self.out.av1_rpu_size();
        (edited.as_deref())
            .map(|edited| t35::from_rpu_nal(edited, rpu_size))
            .transpose()
            .map_err(in_frame)
    }

    /// The edit of the own HDR10+ of the AV1 unit `decoded`. `metadata`
    /// holds the dynamic metadata of each of the unit's OBUs. A drop takes
    /// the HDR10+ out, and else it stays. HDR10+ that stays goes into the
    /// pass's own metadata files
    fn own_av1_hdr10plus_edit(
        &mut self,
        decoded: u64,
        metadata: &[Option<DynamicMetadata>],
    ) -> Result<MetadataEdit<'static>, Failure> {
        let mut found = (metadata.iter()).filter_map(|found| match found {
            Some(DynamicMetadata::Hdr10Plus(t35)) => Some(*t35),
            _ => None,
        });
        if self.drop_hdr10plus {
            let edit = match found.next() {
                Some(_) => MetadataEdit::Drop,
                None => MetadataEdit::Keep,
            };
            return Ok(edit);
        }

        if let Some(extracts) = &mut self.extracts {
            for t35 in found {
                extracts.hdr10plus(decoded, t35.to_vec())?;
            }
        }

        Ok(MetadataEdit::Keep)
    }

    /// The failure of the AV1 unit the pass reads, which shows no frame. A
    /// pass that writes a metadata file names what it puts before the shown
    /// frame. The HEVC pass names what it puts before the first slice
    fn no_shown_frame_failure(&self) -> Failure {
        let put = match &self.injection {
            Some(injection) if injection.writes_hdr10plus() => " to put its HDR10+ metadata before",
            Some(injection) if injection.writes_rpus() => " to put its RPU before",
            _ => "",
        };

        Failure::Stream(format!(
            "frame {} in stream order has no shown frame{put}",
            self.decoded
        ))
    }

    /// Writes the access units whose metadata from the files is known. The
    /// HDR10+ SEI goes before the unit's first slice, as hdr10plus_tool
    /// places it. The RPU goes after its last NAL unit, as dovi_tool places
    /// it
    fn release(&mut self) -> Result<(), Failure> {
        let Some(injection) = &mut self.injection else {
            return Ok(());
        };
        while let Some(ready) = injection.ready()? {
            let rewritten = match (&self.edits, &ready.rpu) {
                (Some(edits), Some(rpu)) => Some(edits.rewrite(rpu).map_err(|e| {
                    Failure::Stream(format!("RPU {} of the RPU file: {e}", ready.display))
                })?),
                _ => None,
            };

            let rpu = rewritten.as_deref().or(ready.rpu.as_deref());
            let (head, tail) = ready.nals.split_at(ready.slice);
            self.out.begin_unit(ready.decoded)?;
            for nal in head {
                self.out.nal(nal)?;
            }

            if let Some(sei) = &ready.hdr10plus {
                if let Some(extracts) = &mut self.extracts {
                    extracts.sei(ready.decoded, sei)?;
                }

                self.out.nal(sei)?;
            }

            for nal in tail {
                self.out.nal(nal)?;
            }

            if let Some(rpu) = rpu {
                if let Some(extracts) = &mut self.extracts {
                    extracts.rpu(ready.decoded, rpu);
                }

                self.out.nal(rpu)?;
            }

            self.out.end_unit()?;
        }

        Ok(())
    }

    /// Writes the access units still waiting, then the metadata files. Returns
    /// the Writer so it isn't dropped before all data is written
    pub(crate) fn finish(mut self) -> Result<(Summary, W), Failure> {
        if let Some(injection) = &mut self.injection {
            for (decoded, nals) in injection.finish()? {
                self.out.begin_unit(decoded)?;
                for nal in &nals {
                    self.out.nal(nal)?;
                }

                self.out.end_unit()?;
            }
        }
        let repeated = match &self.extracts {
            Some(extracts) => extracts.write()?,
            None => Repeated::default(),
        };

        let summary = Summary {
            rpus: self.rpus,
            duplicates: self.duplicates,
            unread_seis: self.unread_seis,
            repeated,
            grown_under_decoder_model: self.grown_under_decoder_model,
            read_warnings: Vec::new(),
        };
        Ok((summary, self.out))
    }
}

/// The failure of the unit `decoded` for `reason`
pub(super) fn frame_failure(decoded: u64, reason: &str) -> Failure {
    Failure::Stream(format!("frame {decoded} in stream order: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::super::writer::{AnnexBWriter, START_CODE};
    use super::super::{NalBuf, Stream, StreamBuf};
    use super::*;
    use crate::probe::Enhancement;
    use crate::spec::{ActiveArea, CmVersion};
    use crate::testing::{annex_b, nals, rpu_nal};

    // hand-made NALs: the header bytes name the type, the rest is filler
    const VPS: Nal = &[0x40, 0x01, 0x0C, 0x01];
    const SPS: Nal = &[0x42, 0x01, 0x01, 0x02];
    const PPS: Nal = &[0x44, 0x01, 0xC0];
    const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10, 0x20];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
    const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];
    const SEI_PLAIN: Nal = &[0x4E, 0x01, 0x05, 0x03, 0x01, 0x02, 0x03, 0x80];

    /// The NAL unit type of each NAL unit
    fn kinds(stream: Stream) -> Vec<u8> {
        nals(stream).iter().map(|n| n[0] >> 1).collect()
    }

    fn run(
        stream: Stream,
        dolby_vision: Option<DolbyVision>,
        hdr10plus: Option<Hdr10Plus>,
    ) -> (StreamBuf, Summary) {
        let mut out = Vec::new();
        let writer = AnnexBWriter(&mut out);
        let mut pass = Pass::new(writer, dolby_vision.as_ref(), hdr10plus.as_ref());
        for nal in nals(stream) {
            pass.nal(nal).unwrap();
        }
        let (summary, _) = pass.finish().unwrap();
        (out, summary)
    }

    fn target(target: DvTarget) -> Option<DolbyVision> {
        Some(DolbyVision {
            target,
            ..DolbyVision::default()
        })
    }

    #[test]
    fn profile_81_drops_the_enhancement_layer_and_rewrites_the_rpu() {
        let rpu = rpu_nal("transformers");
        let input = annex_b(&[VPS, SPS, PPS, IDR, &rpu, EL, TRAIL, &rpu, EL]);

        let (out, summary) = run(&input, target(DvTarget::Profile81), None);
        assert_eq!(kinds(&out), [32, 33, 34, 19, 62, 1, 62]);
        assert_eq!(
            summary,
            Summary {
                rpus: 2,
                duplicates: 0,
                unread_seis: 0,
                repeated: Repeated::default(),
                grown_under_decoder_model: 0,
                read_warnings: Vec::new(),
            }
        );
        let written = super::super::rpu_info(nals(&out)[4]).unwrap();
        assert_eq!((written.profile, written.enhancement), (8, None));
        assert!(out.starts_with(&START_CODE));
        assert_eq!(
            out.windows(4).filter(|w| *w == START_CODE).count(),
            7,
            "every NAL behind a four-byte start code"
        );
    }

    #[test]
    fn each_target_leaves_the_layers_it_says() {
        let rpu = rpu_nal("transformers");
        let input = annex_b(&[IDR, &rpu, EL]);

        let (mel, _) = run(&input, target(DvTarget::Mel), None);
        assert_eq!(kinds(&mel), [19, 62, 63], "MEL keeps the layer");
        let written = super::super::rpu_info(nals(&mel)[1]).unwrap();
        assert_eq!(written.enhancement, Some(Enhancement::Mel));

        let (removed, summary) = run(&input, target(DvTarget::Removed), None);
        assert_eq!(kinds(&removed), [19]);
        assert_eq!(summary.rpus, 1, "the dropped RPUs are still counted");

        let (mapped, _) = run(&input, target(DvTarget::Profile81Mapped), None);
        assert_eq!(kinds(&mapped), [19, 62]);
        assert!(super::super::rpu_info(nals(&mapped)[1]).unwrap().mapped);

        // Keep alone copies the bytes
        let (kept, _) = run(&input, target(DvTarget::Keep), None);
        assert_eq!(kept, input);
        let (untouched, _) = run(&input, None, None);
        assert_eq!(untouched, input);

        // Keep with an edit rewrites the RPU and keeps the layer
        let (cropped, _) = run(
            &input,
            Some(DolbyVision {
                active_area: Some(ActiveArea::Crop),
                cm_version: Some(CmVersion::V29),
                ..DolbyVision::default()
            }),
            None,
        );
        assert_eq!(kinds(&cropped), [19, 62, 63]);
        let written = super::super::rpu_info(nals(&cropped)[1]).unwrap();
        assert_eq!(
            (written.profile, written.active_area),
            (7, Some([0, 0, 0, 0]))
        );
    }

    #[test]
    fn a_second_rpu_before_the_next_slice_is_dropped() {
        let rpu = rpu_nal("transformers");
        let input = annex_b(&[IDR, &rpu, &rpu, TRAIL, &rpu]);

        let (out, summary) = run(&input, target(DvTarget::Profile81), None);
        assert_eq!(kinds(&out), [19, 62, 1, 62]);
        assert_eq!(
            summary,
            Summary {
                rpus: 3,
                duplicates: 1,
                unread_seis: 0,
                repeated: Repeated::default(),
                grown_under_decoder_model: 0,
                read_warnings: Vec::new(),
            }
        );
    }

    #[test]
    fn the_hdr10plus_sei_goes_with_the_drop() {
        let hdr10plus: NalBuf = [0x4E, 0x01, 0x04, 0x0A]
            .into_iter()
            .chain([0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01, 1, 2, 3])
            .chain([0x80])
            .collect();
        let input = annex_b(&[SEI_PLAIN, &hdr10plus, IDR]);

        let (out, _) = run(&input, None, Some(Hdr10Plus::Drop));
        assert_eq!(nals(&out), [SEI_PLAIN, IDR]);
        let (kept, _) = run(&input, None, None);
        assert_eq!(kept, input);
    }
}
