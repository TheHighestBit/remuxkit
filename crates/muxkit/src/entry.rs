use super::Error;
use super::ebml::{Header, Rebuilt, children, read_uint, rebuild_to_end, write_element};
use super::id::{self, Id};

/// One entry of Tracks. It holds the entry's children as bytes, so a child
/// that no method names is kept
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackEntry {
    /// The entry's data: its children, one after another
    data: Vec<u8>,
}

impl TrackEntry {
    /// The entry whose data is `data`, as a source's Tracks holds it. Fails
    /// when the data does not read as children
    pub fn from_source(data: &[u8]) -> Result<TrackEntry, Error> {
        children(data)?;

        Ok(TrackEntry {
            data: data.to_vec(),
        })
    }

    /// The entry's data, as a TrackEntry element holds it
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn number(&self) -> Option<u64> {
        self.child(id::TRACK_NUMBER)
            .and_then(|data| read_uint(data).ok())
    }

    pub fn uid(&self) -> Option<u64> {
        self.child(id::TRACK_UID)
            .and_then(|data| read_uint(data).ok())
    }

    pub fn codec_private(&self) -> Option<&[u8]> {
        self.child(id::CODEC_PRIVATE)
    }

    /// The data of the first child with `id`
    pub fn child(&self, id: Id) -> Option<&[u8]> {
        // the data read as children when the entry was made
        let fields = children(&self.data).unwrap_or_default();

        fields
            .into_iter()
            .find(|field| field.header.id == id)
            .map(|field| field.data)
    }

    /// `None` removes the CodecPrivate
    pub fn set_codec_private(&mut self, codec_private: Option<&[u8]>) {
        self.set_child(id::CODEC_PRIVATE, codec_private);
    }

    /// Sets or removes any child. `data` is the child's data. A child that
    /// is set takes the place of the first one of its ID, and the others of
    /// that ID go. One the entry lacks goes at its end
    pub fn set_child(&mut self, id: Id, data: Option<&[u8]>) {
        let mut left = data;
        let mut body = Vec::new();
        let header = Header::new(id::TRACK_ENTRY, 0);
        let rebuilt = rebuild_to_end(&mut body, header, &self.data, |out, rebuilt| {
            match rebuilt {
                Rebuilt::Child(child) if child.header.id == id => {
                    if let Some(data) = left.take() {
                        write_element(out, id, data);
                    }
                }
                Rebuilt::Child(child) => out.extend_from_slice(child.bytes),
                Rebuilt::End => {
                    if let Some(data) = left.take() {
                        write_element(out, id, data);
                    }
                }
            }
            Ok(())
        });

        // the data read as children when the entry was made
        if rebuilt.is_ok() {
            self.data = body;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Element, track_entry};

    fn entry(rest: Vec<Element>) -> TrackEntry {
        TrackEntry::from_source(&track_entry(3, 103, rest).data()).unwrap()
    }

    #[test]
    fn an_entry_gives_its_number_its_uid_and_any_child() {
        let private = Element::Data(id::CODEC_PRIVATE, vec![1, 2, 3]);
        let unnamed = Element::Data(0x6FAB, vec![9]);
        let entry = entry(vec![private, unnamed]);

        assert_eq!((entry.number(), entry.uid()), (Some(3), Some(103)));
        assert_eq!(entry.codec_private(), Some(&[1, 2, 3][..]));
        assert_eq!(entry.child(0x6FAB), Some(&[9][..]));
        assert_eq!(entry.child(id::NAME), None);
    }

    #[test]
    fn data_that_does_not_read_as_children_is_no_entry() {
        // a child that says it has more bytes than follow
        assert!(TrackEntry::from_source(&[0xD7, 0x84, 1]).is_err());
    }

    #[test]
    fn a_set_child_takes_the_place_of_its_kind_and_the_rest_stays() {
        let name = |name: &str| Element::Data(id::NAME, name.as_bytes().to_vec());
        let unnamed = Element::Data(0x6FAB, vec![9]);
        let mut entry = entry(vec![name("one"), unnamed.clone(), name("two")]);

        entry.set_child(id::NAME, Some(b"new"));
        let expected = track_entry(3, 103, vec![name("new"), unnamed.clone()]);
        assert_eq!(entry.data(), expected.data());

        // a child the entry lacks goes at its end
        entry.set_codec_private(Some(&[7]));
        assert_eq!(entry.codec_private(), Some(&[7][..]));
        let private = Element::Data(id::CODEC_PRIVATE, vec![7]);
        let expected = track_entry(3, 103, vec![name("new"), unnamed.clone(), private]);
        assert_eq!(entry.data(), expected.data());

        entry.set_codec_private(None);
        entry.set_child(id::NAME, None);
        assert_eq!(entry.data(), track_entry(3, 103, vec![unnamed]).data());
    }
}
