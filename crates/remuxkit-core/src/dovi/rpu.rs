use std::panic;

use dolby_vision::rpu::ConversionMode;
use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::blocks::{ExtMetadataBlock, ExtMetadataBlockLevel6};
use dolby_vision::rpu::rpu_data_mapping::{DoviMappingMethod, RpuDataMapping};
use dolby_vision::rpu::rpu_data_nlq::DoviELType;
use hevc_parser::hevc::NAL_UNSPEC62;

use super::{Nal, NalBuf};
use crate::probe::{Enhancement, Level6, RpuInfo};
use crate::spec::{ActiveArea, CmVersion, DolbyVision, DvTarget};

/// What one RPU NAL says. `None` when the bytes are not an RPU, and for an
/// RPU the dolby_vision crate cannot read. The crate panics on some
/// damaged RPUs
pub(crate) fn rpu_info(nal: Nal) -> Option<RpuInfo> {
    let parsed = panic::catch_unwind(|| DoviRpu::parse_unspec62_nalu(nal));

    parsed.ok()?.ok().map(|rpu| describe(&rpu))
}

/// Whether `nal` is a unit of type 62 that holds no RPU that reads. An RPU
/// ends with a checksum, so one that the end of its stream cuts does not
/// read
pub(crate) fn is_unread_rpu(nal: Nal) -> bool {
    let is_rpu = nal.first().is_some_and(|first| first >> 1 == NAL_UNSPEC62);

    is_rpu && rpu_info(nal).is_none()
}

pub(crate) fn describe(rpu: &DoviRpu) -> RpuInfo {
    let dm = rpu.vdr_dm_data.as_ref();
    let active_area = dm
        .and_then(|d| d.get_block(5))
        .and_then(|block| match block {
            ExtMetadataBlock::Level5(l5) => Some([
                l5.active_area_left_offset,
                l5.active_area_right_offset,
                l5.active_area_top_offset,
                l5.active_area_bottom_offset,
            ]),
            _ => None,
        });
    let level6 = dm
        .and_then(|d| d.get_block(6))
        .and_then(|block| match block {
            ExtMetadataBlock::Level6(l6) => Some(Level6 {
                max_display_mastering_luminance: l6.max_display_mastering_luminance,
                min_display_mastering_luminance: l6.min_display_mastering_luminance,
                max_content_light_level: l6.max_content_light_level,
                max_frame_average_light_level: l6.max_frame_average_light_level,
            }),
            _ => None,
        });

    RpuInfo {
        profile: rpu.dovi_profile,
        enhancement: rpu.el_type.as_ref().map(|el| match el {
            DoviELType::MEL => Enhancement::Mel,
            DoviELType::FEL => Enhancement::Fel,
        }),
        dm_version: if dm.is_some_and(|d| d.cmv40_metadata.is_some()) {
            2
        } else {
            1
        },
        active_area,
        level6,
        mapped: rpu.rpu_data_mapping.as_ref().is_some_and(mapped),
        el_units: false,
        rpus_in_access_unit: 1,
    }
}

/// Whether the mapping curves change the picture. Profile 8.1 carries the
/// identity curve: one piece, first order, coefficients 0 and 1
fn mapped(mapping: &RpuDataMapping) -> bool {
    mapping.curves.iter().any(|curve| {
        let identity = curve.polynomial.as_ref().is_some_and(|p| {
            p.poly_order_minus1.as_slice() == [0]
                && p.poly_coef_int.len() == 1
                && p.poly_coef_int[0].as_slice() == [0, 1]
                && p.poly_coef.len() == 1
                && p.poly_coef[0].as_slice() == [0, 0]
        });
        curve.num_pivots_minus2 != 0
            || curve.mapping_idc != DoviMappingMethod::Polynomial
            || !identity
    })
}

/// What an encode does to the picture of a track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureChange {
    /// The pixels cut off each side of the source picture: left, right,
    /// top, bottom. They are the container's crop and the encode's, added
    pub(crate) cut: [u32; 4],
    /// The width and height of the source picture, before the cut
    pub(crate) source: (u32, u32),
    /// The width and height of the encoded picture
    pub(crate) encoded: (u32, u32),
}

impl PictureChange {
    /// Whether the encode moves the area an RPU's L5 offsets describe
    pub(crate) fn moves_the_active_area(&self) -> bool {
        self.cut != [0; 4] || self.encoded != self.source
    }

    /// L5 offsets of the source picture, as they lie in the encoded
    /// picture. `offsets` and the result are in the order left, right,
    /// top, bottom. An offset loses what the cut takes off its side, and
    /// is then scaled with the picture
    fn moved_offsets(&self, offsets: [u16; 4]) -> [u16; 4] {
        let [cut_left, cut_right, cut_top, cut_bottom] = self.cut;
        let inner_width = (self.source.0).saturating_sub(cut_left.saturating_add(cut_right));
        let inner_height = (self.source.1).saturating_sub(cut_top.saturating_add(cut_bottom));
        let moved = |offset: u16, cut: u32, encoded: u32, inner_side: u32| {
            let inside = u64::from(u32::from(offset).saturating_sub(cut));
            let (encoded, inner_side) = (u64::from(encoded), u64::from(inner_side.max(1)));
            // to the nearest pixel
            let scaled = (inside * encoded + inner_side / 2) / inner_side;

            u16::try_from(scaled).unwrap_or(u16::MAX)
        };
        let [left, right, top, bottom] = offsets;
        let (width, height) = self.encoded;

        [
            moved(left, cut_left, width, inner_width),
            moved(right, cut_right, width, inner_width),
            moved(top, cut_top, height, inner_height),
            moved(bottom, cut_bottom, height, inner_height),
        ]
    }
}

/// The edits of one pass on every RPU, in the order dovi_tool's editor
/// applies them
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Edits {
    cm29: bool,
    mode: Option<ConversionMode>,
    /// Whether every RPU's mapping becomes the identity after the
    /// conversion. The conversion to 8.1 removes the mapping of a FEL's
    /// RPUs and keeps a MEL's
    remove_mapping: bool,
    level6: Option<Level6>,
    /// What an encode does to the picture the L5 offsets lie in
    picture: Option<PictureChange>,
    active_area: Option<ActiveArea>,
}

impl Edits {
    /// The edits `dolby_vision` asks for. `None` when the RPU is copied
    /// as it is
    pub(crate) fn of(dolby_vision: &DolbyVision) -> Option<Edits> {
        let mode = match dolby_vision.target {
            DvTarget::Keep | DvTarget::Removed => None,
            DvTarget::Profile81 => Some(ConversionMode::To81),
            DvTarget::Profile81Mapped => Some(ConversionMode::To81MappingPreserved),
            DvTarget::Mel => Some(ConversionMode::ToMel),
            DvTarget::Profile84 => Some(ConversionMode::To84),
        };
        let edits = Edits {
            cm29: dolby_vision.cm_version == Some(CmVersion::V29),
            mode,
            remove_mapping: false,
            level6: dolby_vision.level6,
            picture: None,
            active_area: dolby_vision.active_area,
        };
        let noop = !edits.cm29
            && edits.mode.is_none()
            && edits.level6.is_none()
            && edits.active_area.is_none();

        (!noop).then_some(edits)
    }

    /// `edits` with the L5 offsets of every RPU moved into the picture an
    /// encode makes. `picture` says what the encode does to the picture.
    /// An active area the edits set is written after that, so it stays as
    /// it was asked. `edits` comes back as it is when the encode leaves
    /// the picture as it was
    pub(crate) fn moving_active_area(
        edits: Option<Edits>,
        picture: PictureChange,
    ) -> Option<Edits> {
        if !picture.moves_the_active_area() {
            return edits;
        }

        Some(Edits {
            picture: Some(picture),
            ..edits.unwrap_or_default()
        })
    }

    /// `edits` with every RPU's mapping removed after the conversion. A
    /// baked picture is already mapped, so its RPUs map by the identity
    pub(crate) fn removing_every_mapping(edits: Option<Edits>) -> Edits {
        Edits {
            remove_mapping: true,
            ..edits.unwrap_or_default()
        }
    }

    /// The RPU NAL `nal` with the edits applied, as a NAL again
    pub(crate) fn rewrite(&self, nal: Nal) -> Result<NalBuf, String> {
        let mut rpu = DoviRpu::parse_unspec62_nalu(nal).map_err(|e| e.to_string())?;
        self.apply(&mut rpu).map_err(|e| e.to_string())?;
        rpu.write_hevc_unspec62_nalu().map_err(|e| e.to_string())
    }

    fn apply(&self, rpu: &mut DoviRpu) -> anyhow::Result<()> {
        if self.cm29 {
            rpu.remove_cmv40_extension_metadata()?;
        }
        if let Some(mode) = self.mode {
            rpu.convert_with_mode(mode)?;
        }
        if self.remove_mapping {
            rpu.remove_mapping();
        }
        if let Some(l6) = self.level6
            && let Some(dm) = rpu.vdr_dm_data.as_mut()
        {
            dm.replace_metadata_block(ExtMetadataBlock::Level6(ExtMetadataBlockLevel6 {
                max_display_mastering_luminance: l6.max_display_mastering_luminance,
                min_display_mastering_luminance: l6.min_display_mastering_luminance,
                max_content_light_level: l6.max_content_light_level,
                max_frame_average_light_level: l6.max_frame_average_light_level,
            }))?;
            // the writer keeps the old CRC unless told the RPU changed
            rpu.modified = true;
        }
        // an RPU without an L5 block says nothing of the active area, and
        // gets no block
        if let Some(picture) = &self.picture
            && let Some(dm) = rpu.vdr_dm_data.as_ref()
            && let Some(ExtMetadataBlock::Level5(l5)) = dm.get_block(5)
        {
            let offsets = [
                l5.active_area_left_offset,
                l5.active_area_right_offset,
                l5.active_area_top_offset,
                l5.active_area_bottom_offset,
            ];
            let [left, right, top, bottom] = picture.moved_offsets(offsets);
            rpu.set_active_area_offsets(left, right, top, bottom)?;
        }
        match self.active_area {
            Some(ActiveArea::Crop) => rpu.crop()?,
            Some(ActiveArea::Offsets {
                left,
                right,
                top,
                bottom,
            }) => rpu.set_active_area_offsets(left, right, top, bottom)?,
            None => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::rpu_nal;

    #[test]
    fn the_fixture_rpu_is_profile_7_fel_with_its_letterbox_and_fallback_values() {
        let info = rpu_info(&rpu_nal("transformers")).unwrap();
        assert_eq!(
            info,
            RpuInfo {
                profile: 7,
                enhancement: Some(Enhancement::Fel),
                dm_version: 1,
                active_area: Some([0, 0, 280, 280]),
                level6: Some(Level6 {
                    max_display_mastering_luminance: 4000,
                    min_display_mastering_luminance: 50,
                    max_content_light_level: 5183,
                    max_frame_average_light_level: 1180,
                }),
                mapped: true,
                el_units: false,
                rpus_in_access_unit: 1,
            }
        );

        // CM v4.0, the identity mapping of a converted profile 8 stream
        let info = rpu_info(&rpu_nal("pianist")).unwrap();
        assert_eq!((info.profile, info.dm_version, info.mapped), (8, 2, false));
        assert_eq!(info.active_area, Some([0, 0, 42, 42]));

        assert_eq!(rpu_info(b"not an rpu"), None);
        assert_eq!(rpu_info(&[0x7C, 0x01]), None);
    }

    #[test]
    fn each_edit_is_read_back_from_the_rewritten_rpu() {
        let nal = rpu_nal("transformers");
        let rewritten = |dv: DolbyVision| {
            let edits = Edits::of(&dv).expect("an edit");
            rpu_info(&edits.rewrite(&nal).unwrap()).unwrap()
        };
        let target = |target| DolbyVision {
            target,
            ..DolbyVision::default()
        };

        let p81 = rewritten(target(DvTarget::Profile81));
        assert_eq!((p81.profile, p81.enhancement, p81.mapped), (8, None, false));
        let mapped = rewritten(target(DvTarget::Profile81Mapped));
        assert_eq!((mapped.profile, mapped.mapped), (8, true));
        let mel = rewritten(target(DvTarget::Mel));
        assert_eq!((mel.profile, mel.enhancement), (7, Some(Enhancement::Mel)));
        assert_eq!(rewritten(target(DvTarget::Profile84)).profile, 8);

        let cropped = rewritten(DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        });
        assert_eq!(cropped.active_area, Some([0, 0, 0, 0]));
        assert_eq!(cropped.profile, 7, "Keep leaves the profile");
        let offsets = rewritten(DolbyVision {
            active_area: Some(ActiveArea::Offsets {
                left: 1,
                right: 2,
                top: 3,
                bottom: 4,
            }),
            ..DolbyVision::default()
        });
        assert_eq!(offsets.active_area, Some([1, 2, 3, 4]));

        let l6 = Level6 {
            max_display_mastering_luminance: 1000,
            min_display_mastering_luminance: 1,
            max_content_light_level: 900,
            max_frame_average_light_level: 300,
        };
        let lit = rewritten(DolbyVision {
            level6: Some(l6),
            ..DolbyVision::default()
        });
        assert_eq!(lit.level6, Some(l6));

        // CM v2.9 on a v4.0 RPU
        let edits = Edits::of(&DolbyVision {
            cm_version: Some(CmVersion::V29),
            ..DolbyVision::default()
        })
        .unwrap();
        let v29 = rpu_info(&edits.rewrite(&rpu_nal("pianist")).unwrap()).unwrap();
        assert_eq!(v29.dm_version, 1);

        assert_eq!(
            Edits::of(&DolbyVision::default()),
            None,
            "Keep alone copies"
        );
        assert_eq!(Edits::of(&target(DvTarget::Removed)), None, "Removed drops");
        assert!(edits.rewrite(b"junk").is_err());
    }

    #[test]
    fn a_bake_removes_the_mapping_of_every_rpu() {
        let edits_to = |target| {
            Edits::of(&DolbyVision {
                target,
                ..DolbyVision::default()
            })
        };
        // the fixture's FEL, made a MEL, keeps its mapping at 8.1
        let fel = rpu_nal("transformers");
        let mel = edits_to(DvTarget::Mel).unwrap().rewrite(&fel).unwrap();
        let converted = edits_to(DvTarget::Profile81)
            .unwrap()
            .rewrite(&mel)
            .unwrap();
        assert!(rpu_info(&converted).unwrap().mapped);

        let baked = Edits::removing_every_mapping(edits_to(DvTarget::Profile81));
        let info = rpu_info(&baked.rewrite(&mel).unwrap()).unwrap();
        assert_eq!((info.profile, info.mapped), (8, false));
        let unconverted = Edits::removing_every_mapping(None).rewrite(&mel).unwrap();
        assert!(!rpu_info(&unconverted).unwrap().mapped);
    }

    #[test]
    fn the_l5_offsets_move_into_the_picture_an_encode_makes() {
        let cropped = PictureChange {
            cut: [0, 0, 276, 276],
            source: (3840, 2160),
            encoded: (3840, 1608),
        };
        // a crop of less than the offsets, and of more
        assert_eq!(cropped.moved_offsets([0, 0, 280, 280]), [0, 0, 4, 4]);
        assert_eq!(cropped.moved_offsets([0, 0, 276, 100]), [0; 4]);
        let scaled = PictureChange {
            encoded: (1920, 804),
            ..cropped
        };
        assert_eq!(scaled.moved_offsets([0, 0, 280, 281]), [0, 0, 2, 3]);
        assert_eq!(scaled.moved_offsets([240, 100, 276, 276]), [120, 50, 0, 0]);
        assert!(cropped.moves_the_active_area() && scaled.moves_the_active_area());

        // the profile 7 fixture has 280 rows above and below its picture
        let nal = rpu_nal("transformers");
        let moving = |edits: Option<Edits>| Edits::moving_active_area(edits, cropped).unwrap();

        let moved = rpu_info(&moving(None).rewrite(&nal).unwrap()).unwrap();
        assert_eq!(moved.active_area, Some([0, 0, 4, 4]));
        assert_eq!(moved.profile, 7, "nothing else changes");

        // the offsets move after the conversion
        let to_81 = Edits::of(&DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        let converted = rpu_info(&moving(to_81.clone()).rewrite(&nal).unwrap()).unwrap();
        assert_eq!(
            (converted.profile, converted.active_area),
            (8, Some([0, 0, 4, 4]))
        );

        // an RPU without an L5 block gets none
        let mut without = DoviRpu::parse_unspec62_nalu(&nal).unwrap();
        without
            .vdr_dm_data
            .as_mut()
            .unwrap()
            .remove_metadata_level(5);
        without.modified = true;
        let without = without.write_hevc_unspec62_nalu().unwrap();
        assert_eq!(rpu_info(&without).unwrap().active_area, None);
        let moved = rpu_info(&moving(None).rewrite(&without).unwrap()).unwrap();
        assert_eq!(moved.active_area, None);

        // an encode that leaves the picture as it was moves nothing
        let unchanged = PictureChange {
            cut: [0; 4],
            source: (3840, 2160),
            encoded: (3840, 2160),
        };
        assert!(!unchanged.moves_the_active_area());
        assert_eq!(Edits::moving_active_area(None, unchanged), None);
        assert_eq!(Edits::moving_active_area(to_81.clone(), unchanged), to_81);
    }
}
