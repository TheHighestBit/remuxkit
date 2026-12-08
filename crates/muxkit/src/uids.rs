use std::io;

use crate::Error;

/// A UID that is not 0 and that `taken` does not hold, drawn at random
pub(crate) fn drawn(taken: impl Fn(u64) -> bool) -> Result<u64, Error> {
    loop {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(io::Error::from)?;
        let uid = u64::from_be_bytes(bytes);
        if uid != 0 && !taken(uid) {
            return Ok(uid);
        }
    }
}
