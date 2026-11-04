/// ffmpeg's name of the colour primaries of H.273 code `code`
pub(crate) fn primaries_name(code: u64) -> Option<&'static str> {
    Some(match code {
        1 => "bt709",
        2 => "unknown",
        4 => "bt470m",
        5 => "bt470bg",
        6 => "smpte170m",
        7 => "smpte240m",
        8 => "film",
        9 => "bt2020",
        10 => "smpte428",
        11 => "smpte431",
        12 => "smpte432",
        22 => "ebu3213",
        _ => return None,
    })
}

/// ffmpeg's name of the transfer characteristics of H.273 code `code`
pub(crate) fn transfer_name(code: u64) -> Option<&'static str> {
    Some(match code {
        1 => "bt709",
        2 => "unknown",
        4 => "bt470m",
        5 => "bt470bg",
        6 => "smpte170m",
        7 => "smpte240m",
        8 => "linear",
        9 => "log100",
        10 => "log316",
        11 => "iec61966-2-4",
        12 => "bt1361e",
        13 => "iec61966-2-1",
        14 => "bt2020-10",
        15 => "bt2020-12",
        16 => "smpte2084",
        17 => "smpte428",
        18 => "arib-std-b67",
        _ => return None,
    })
}

/// ffmpeg's name of the matrix coefficients of H.273 code `code`
pub(crate) fn matrix_name(code: u64) -> Option<&'static str> {
    Some(match code {
        0 => "gbr",
        1 => "bt709",
        2 => "unknown",
        4 => "fcc",
        5 => "bt470bg",
        6 => "smpte170m",
        7 => "smpte240m",
        8 => "ycgco",
        9 => "bt2020nc",
        10 => "bt2020c",
        11 => "smpte2085",
        12 => "chroma-derived-nc",
        13 => "chroma-derived-c",
        14 => "ictcp",
        15 => "ipt-c2",
        16 => "ycgco-re",
        17 => "ycgco-ro",
        _ => return None,
    })
}

/// ffmpeg's name of a Matroska entry's colour range `code`. Code 3 leaves
/// the range to the matrix and the transfer, which ffmpeg has no name for
pub(crate) fn matroska_range_name(code: u64) -> Option<&'static str> {
    Some(match code {
        0 => "unknown",
        1 => "tv",
        2 => "pc",
        _ => return None,
    })
}

/// ffmpeg's name of the chroma siting of H.273's
/// `chroma_sample_loc_type` `code`, which HEVC's VUI codes
pub(crate) fn sample_location_name(code: u64) -> Option<&'static str> {
    Some(match code {
        0 => "left",
        1 => "center",
        2 => "topleft",
        3 => "top",
        4 => "bottomleft",
        5 => "bottom",
        _ => return None,
    })
}

/// ffmpeg's name of the chroma siting of AV1's `chroma_sample_position`
/// `code`. 0 is unknown, and has no name (AV1 6.4.2)
pub(crate) fn sample_position_name(code: u8) -> Option<&'static str> {
    match code {
        1 => Some("left"),
        2 => Some("topleft"),
        _ => None,
    }
}
