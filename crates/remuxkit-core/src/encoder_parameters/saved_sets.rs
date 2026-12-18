use serde::{Deserialize, Serialize};

use super::table::ParameterTable;
use crate::spec::{EncoderParameters, VideoCodec, VideoEncoder};
use crate::store::Document;

/// The parameters of one encoder under a name, to give an encode later. A
/// set holds parameters alone: no crop, no size and no choice of GPU
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSet {
    pub name: String,
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    /// The encoder's library and its version at the save: `x265 4.3`. It
    /// is for a person who reads the file. A set is checked against the
    /// table of the encoder that runs it
    pub saved_with: String,
    pub parameters: EncoderParameters,
}

impl SavedSet {
    /// A set of `parameters` for the encoder of `table`. Its name is `name`
    /// without the spaces at its ends. `None` for a name of spaces alone
    pub fn new(
        name: &str,
        table: &ParameterTable,
        parameters: EncoderParameters,
    ) -> Option<SavedSet> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }

        Some(SavedSet {
            name: name.to_owned(),
            codec: table.codec,
            encoder: table.encoder,
            saved_with: format!("{} {}", table.library, table.version),
            parameters,
        })
    }

    /// Whether the set is the one named `name` among the sets of `encoder`
    /// for `codec`. Spaces at the ends of either name do not count. A
    /// person may have written the set's name into the file with some
    fn is_named(&self, codec: VideoCodec, encoder: VideoEncoder, name: &str) -> bool {
        (self.codec, self.encoder, self.name.trim()) == (codec, encoder, name.trim())
    }
}

/// Every saved set, as the store keeps them. Each encoder has its own
/// sets, and a name is one set's among them
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSets {
    sets: Vec<SavedSet>,
}

impl Document for SavedSets {
    const NAME: &'static str = "encoder-sets";
    const VERSION: u32 = 1;
}

impl SavedSets {
    /// Every encoder's sets, in the order they were first saved
    pub fn iter(&self) -> std::slice::Iter<'_, SavedSet> {
        self.sets.iter()
    }

    /// The sets of `encoder` for `codec`, in the order they were first
    /// saved
    pub fn of(&self, codec: VideoCodec, encoder: VideoEncoder) -> impl Iterator<Item = &SavedSet> {
        let of_the_encoder = move |set: &&SavedSet| (set.codec, set.encoder) == (codec, encoder);

        self.sets.iter().filter(of_the_encoder)
    }

    /// The set named `name` among the sets of `encoder` for `codec`
    pub fn find(&self, codec: VideoCodec, encoder: VideoEncoder, name: &str) -> Option<&SavedSet> {
        (self.sets.iter()).find(|set| set.is_named(codec, encoder, name))
    }

    /// Keeps `set`. It takes the place of its encoder's set of the same
    /// name, which is returned. A set under a new name goes last
    pub fn save(&mut self, set: SavedSet) -> Option<SavedSet> {
        let SavedSet { codec, encoder, .. } = set;
        let held = (self.sets.iter_mut()).find(|held| held.is_named(codec, encoder, &set.name));
        match held {
            Some(held) => Some(std::mem::replace(held, set)),
            None => {
                self.sets.push(set);
                None
            }
        }
    }

    /// Takes out the set named `name` among the sets of `encoder` for
    /// `codec`, and returns it. `None` when there is no such set
    pub fn remove(
        &mut self,
        codec: VideoCodec,
        encoder: VideoEncoder,
        name: &str,
    ) -> Option<SavedSet> {
        let at = (self.sets.iter()).position(|set| set.is_named(codec, encoder, name))?;

        Some(self.sets.remove(at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_parameters::{read_line, table_of};
    use crate::store::Store;

    const HEVC: VideoCodec = VideoCodec::Hevc;
    const CPU: VideoEncoder = VideoEncoder::Cpu;
    const NVENC: VideoEncoder = VideoEncoder::Nvenc;

    /// A set of `line` for the HEVC encoder `encoder`, under `name`
    fn set(name: &str, encoder: VideoEncoder, line: &str) -> SavedSet {
        let table = table_of(HEVC, encoder).unwrap();
        let parameters = read_line(table, line).unwrap();

        SavedSet::new(name, table, parameters).unwrap()
    }

    fn names<'a>(sets: impl Iterator<Item = &'a SavedSet>) -> Vec<&'a str> {
        sets.map(|set| set.name.as_str()).collect()
    }

    #[test]
    fn a_set_is_named_without_the_spaces_at_its_ends_and_says_what_saved_it() {
        let table = table_of(HEVC, CPU).unwrap();
        let grain = set("  grain, level 5.1 ", CPU, "--crf 17");
        assert_eq!(grain.name, "grain, level 5.1");
        assert_eq!((grain.codec, grain.encoder), (HEVC, CPU));
        assert_eq!(grain.saved_with, format!("x265 {}", table.version));

        let gpu = set("fast", NVENC, "-preset p4");
        let version = &table_of(HEVC, NVENC).unwrap().version;
        assert_eq!(gpu.saved_with, format!("ffmpeg {version}"));

        let no_name = SavedSet::new(" \t", table, EncoderParameters::default());
        assert_eq!(no_name, None);
    }

    #[test]
    fn each_encoder_has_its_own_sets_and_its_own_names() {
        let mut sets = SavedSets::default();
        assert_eq!(sets.save(set("film", CPU, "--crf 17")), None);
        assert_eq!(sets.save(set("film", NVENC, "-cq 22")), None);
        assert_eq!(sets.save(set("grain", CPU, "--crf 15")), None);

        assert_eq!(names(sets.of(HEVC, CPU)), ["film", "grain"]);
        assert_eq!(names(sets.of(HEVC, NVENC)), ["film"]);
        assert_eq!(names(sets.of(VideoCodec::Av1, CPU)), [""; 0]);
        assert_eq!(names(sets.iter()), ["film", "film", "grain"]);

        let found = sets.find(HEVC, NVENC, " film ").unwrap();
        assert_eq!(found.parameters.value_of("cq"), Some("22"));
        assert_eq!(sets.find(HEVC, NVENC, "grain"), None);
        assert_eq!(sets.find(HEVC, CPU, "Film"), None);
    }

    #[test]
    fn a_set_saved_under_a_name_its_encoder_has_takes_that_sets_place() {
        let mut sets = SavedSets::default();
        sets.save(set("film", CPU, "--crf 17"));
        sets.save(set("film", NVENC, "-cq 22"));
        sets.save(set("grain", CPU, "--crf 15"));

        let replaced = sets.save(set("film", CPU, "--crf 19 --no-sao"));
        assert_eq!(replaced, Some(set("film", CPU, "--crf 17")));
        assert_eq!(names(sets.of(HEVC, CPU)), ["film", "grain"]);
        let film = sets.find(HEVC, CPU, "film").unwrap();
        assert_eq!(film.parameters.value_of("crf"), Some("19"));
        // the other encoder's set of that name stays
        let on_the_gpu = sets.find(HEVC, NVENC, "film").unwrap();
        assert_eq!(on_the_gpu.parameters.value_of("cq"), Some("22"));
    }

    #[test]
    fn a_name_written_into_the_file_with_spaces_at_its_ends_is_found_without_them() {
        let spaced = SavedSet {
            name: " film ".to_owned(),
            ..set("film", CPU, "--crf 17")
        };
        let mut sets = SavedSets::default();
        sets.save(spaced.clone());

        assert_eq!(sets.find(HEVC, CPU, "film"), Some(&spaced));
        let replaced = sets.save(set("film", CPU, "--crf 19"));
        assert_eq!(replaced, Some(spaced.clone()));
        sets.save(spaced.clone());
        assert_eq!(sets.remove(HEVC, CPU, "film"), Some(spaced));
        assert_eq!(names(sets.iter()), [""; 0]);
    }

    #[test]
    fn a_removed_set_is_given_back_and_gone() {
        let mut sets = SavedSets::default();
        sets.save(set("film", CPU, "--crf 17"));
        sets.save(set("film", NVENC, "-cq 22"));

        assert_eq!(sets.remove(HEVC, CPU, "grain"), None);
        assert_eq!(
            sets.remove(HEVC, CPU, "film"),
            Some(set("film", CPU, "--crf 17"))
        );
        assert_eq!(sets.find(HEVC, CPU, "film"), None);
        assert_eq!(names(sets.iter()), ["film"]);
        assert_eq!(sets.remove(HEVC, CPU, "film"), None);
    }

    #[test]
    fn the_store_keeps_the_sets_in_a_file_a_person_can_read() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let line = "--preset slower --crf 17 --no-sao";
        let saved = set("grain, level 5.1", CPU, line);
        let version = &table_of(HEVC, CPU).unwrap().version;
        store
            .update(|sets: &mut SavedSets| {
                sets.save(saved.clone());
            })
            .unwrap();

        let file = folder.path().join("encoder-sets.json");
        let expected = format!(
            r#"{{
  "version": 1,
  "sets": [
    {{
      "name": "grain, level 5.1",
      "codec": "hevc",
      "encoder": "cpu",
      "saved_with": "x265 {version}",
      "parameters": [
        {{
          "name": "preset",
          "value": "slower"
        }},
        {{
          "name": "crf",
          "value": "17"
        }},
        {{
          "name": "sao",
          "value": "0"
        }}
      ]
    }}
  ]
}}
"#
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), expected);

        let read: SavedSets = store.read().unwrap();
        assert_eq!(read.find(HEVC, CPU, "grain, level 5.1"), Some(&saved));
    }
}
