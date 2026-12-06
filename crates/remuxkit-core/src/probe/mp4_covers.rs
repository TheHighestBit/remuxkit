use std::path::Path;

use mp4ameta::{ImgBuf, ImgFmt, ReadConfig, Tag};

use super::Attachment;

/// The covers of the MP4 file `input`, its `covr` images, as attachments.
/// Each takes the name mkvmerge gives it. The ids count from 1. `None` when
/// the file is not MP4 or cannot be read
pub(crate) fn covers(input: &Path) -> Option<Vec<Attachment>> {
    let images = mp4_cover_images(input)?;
    let covers = images.into_iter().zip(1..).map(|(image, id)| {
        let (name, media_type) = mp4_cover_name(image.fmt);
        Attachment {
            id,
            filename: Some(name.to_owned()),
            mimetype: Some(media_type.to_owned()),
            size: Some(image.data.len() as u64),
            description: None,
            uid: None,
        }
    });

    Some(covers.collect())
}

/// The file name and the media type mkvmerge gives an MP4 file's cover of
/// `format`
pub(crate) fn mp4_cover_name(format: ImgFmt) -> (&'static str, &'static str) {
    match format {
        ImgFmt::Bmp => ("cover.bmp", "image/bmp"),
        ImgFmt::Jpeg => ("cover.jpg", "image/jpeg"),
        ImgFmt::Png => ("cover.png", "image/png"),
    }
}

/// The `covr` images of the MP4 file `input` that hold bytes, in the order
/// of the file. An image without bytes is left out. The place of an image
/// among them, from 1, is the id of its attachment. `None` when the file is
/// not MP4 or cannot be read
pub(crate) fn mp4_cover_images(input: &Path) -> Option<Vec<ImgBuf>> {
    // TODO: read the covers of a file whose `moov` is compressed
    let images_alone = ReadConfig {
        read_meta_items: true,
        read_image_data: true,
        ..ReadConfig::NONE
    };
    let mut tag = Tag::read_with_path(input, &images_alone).ok()?;
    let images = tag.take_artworks().filter(|image| !image.data.is_empty());

    Some(images.collect())
}

#[cfg(test)]
mod tests {
    use mp4ameta::{Data, Fourcc, Img, ImgFmt};

    use super::*;
    use crate::testing::{self, run_tool};

    #[test]
    fn each_cover_is_an_attachment_named_as_mkvmerge_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("in.mp4");
        let sine = ["-f", "lavfi", "-i", "sine=duration=0.1", "-c:a", "aac"];
        let out = mp4.to_string_lossy().into_owned();
        run_tool(
            &testing::ffmpeg(),
            &[&["-v", "error"], &sine[..], &[&out]].concat(),
        );
        assert_eq!(covers(&mp4).unwrap().len(), 0, "no covers yet");

        let mut tag = Tag::read_from_path(&mp4).unwrap();
        tag.add_artwork(Img::new(ImgFmt::Png, vec![1; 40]));
        tag.add_artwork(Img::new(ImgFmt::Jpeg, vec![2; 30]));
        // text among the covers, which is no image
        tag.add_data(Fourcc(*b"covr"), Data::Utf8("no image".to_owned()));
        tag.write_to_path(&mp4).unwrap();

        let described = |a: &Attachment| {
            let name = a.filename.clone().unwrap();
            (a.id, name, a.mimetype.clone().unwrap(), a.size, a.uid)
        };
        let found: Vec<_> = covers(&mp4).unwrap().iter().map(described).collect();
        let png = (
            1,
            "cover.png".to_owned(),
            "image/png".to_owned(),
            Some(40),
            None,
        );
        let jpeg = (
            2,
            "cover.jpg".to_owned(),
            "image/jpeg".to_owned(),
            Some(30),
            None,
        );
        assert_eq!(found, [png, jpeg]);

        let not_mp4 = dir.path().join("in.mkv");
        std::fs::write(&not_mp4, testing::matroska_hevc(&[], &[])).unwrap();
        assert!(covers(&not_mp4).is_none());
    }
}
