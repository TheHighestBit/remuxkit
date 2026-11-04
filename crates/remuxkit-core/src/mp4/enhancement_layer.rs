use hevc_parser::hevc::{NAL_AUD, NAL_PPS, NAL_SPS, NAL_UNSPEC63, NAL_VPS};

use crate::dovi::{EL_WRAPPER, Failure, Nal, NalBuf, Record, is_irap, nal_type};

/// The enhancement layer's VPS, SPS and PPS from an `hvcE`, each wrapped
/// in a type 63 unit as a single-track profile 7 sample carries them
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnhancementLayerSets {
    wrapped: Vec<NalBuf>,
}

// TODO: step 8 (the pass) puts these into the MP4 arm of `Source`
#[allow(dead_code)]
impl EnhancementLayerSets {
    /// The sets of the body of an `hvcE`, an HEVC configuration record.
    /// `None` when it holds no VPS, SPS or PPS, as the P7 clip's holds
    /// none
    pub(crate) fn of_hvce(hvce: &[u8]) -> Result<Option<EnhancementLayerSets>, Failure> {
        let record = Record::parse(hvce)?;
        let wrapped: Vec<NalBuf> = (record.parameter_sets.iter())
            .map(|set| [&EL_WRAPPER[..], set].concat())
            .collect();

        Ok((!wrapped.is_empty()).then_some(EnhancementLayerSets { wrapped }))
    }

    /// The sets, each wrapped in its type 63 unit
    pub(crate) fn wrapped(&self) -> &[NalBuf] {
        &self.wrapped
    }
}

/// The NAL units of a sample, with the enhancement layer's sets put into
/// its EL when a decoder of the EL needs them there. `first` says whether
/// the sample opens the track. The first sample needs them, and so does an
/// IRAP of the base layer.
///
/// A sample whose EL carries a VPS, an SPS or a PPS of its own comes back
/// as it is. So does one with no EL. The test reads the types the type 63
/// units wrap, since the outer type of each is 63. Otherwise the sets go
/// right after the EL's own access unit delimiter, the first type 63 unit
/// that wraps type 35. Without that delimiter they go before the first type
/// 63 unit. Sets in front of the base layer's units would close the
/// previous EL access unit once the EL is unwrapped in order
/// (`fel/layers.rs`)
// TODO: step 8 (the pass) calls it in the MP4 arm of `Source`
#[allow(dead_code)]
pub(crate) fn with_enhancement_layer_sets<'a>(
    nals: Vec<Nal<'a>>,
    first: bool,
    sets: &'a EnhancementLayerSets,
) -> Vec<Nal<'a>> {
    let needs_them = first || is_irap(&nals);
    let wrapped_types = || (nals.iter()).filter_map(|nal| wrapped_type(nal));
    if !needs_them || wrapped_types().any(|kind| matches!(kind, NAL_VPS | NAL_SPS | NAL_PPS)) {
        return nals;
    }

    let el_delimiter = (nals.iter()).position(|nal| wrapped_type(nal) == Some(NAL_AUD));
    let first_el = (nals.iter()).position(|nal| nal_type(nal) == Some(NAL_UNSPEC63));
    let at = match (el_delimiter, first_el) {
        (Some(delimiter), _) => delimiter + 1,
        (None, Some(first_el)) => first_el,
        (None, None) => return nals,
    };
    let sets = sets.wrapped.iter().map(Vec::as_slice);

    (nals[..at].iter().copied())
        .chain(sets)
        .chain(nals[at..].iter().copied())
        .collect()
}

/// The type of the unit a type 63 unit wraps. `None` for any other unit
fn wrapped_type(nal: Nal) -> Option<u8> {
    match nal {
        [_, _, wrapped @ ..] if nal_type(nal) == Some(NAL_UNSPEC63) => nal_type(wrapped),
        _ => None,
    }
}
