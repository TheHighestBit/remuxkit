use remuxkit_core::encoder_parameters::{SavedSet, SavedSets, read_line, table_of, write_line};
use remuxkit_core::spec::{VideoCodec, VideoEncoder};
use remuxkit_core::store::Store;

use super::transform::{missing_set, owner_of_sets, unread_line};
use crate::SetsAction;
use crate::theme::{BOLD, Theme};

/// Before a set's name in a listing
const NAME_INDENT: &str = "  ";

/// List the saved sets of the user's store, or do `action` to them. A
/// store whose file does not read fails each of the three, and the file
/// stays as it is
pub(crate) fn run(action: Option<SetsAction>) -> anyhow::Result<()> {
    let store = Store::open()?;
    match action {
        None => {
            let sets: SavedSets = store.read()?;
            anstream::print!("{}", render(&sets, &Theme::detect()));
        }
        Some(SetsAction::Save {
            name,
            codec,
            line,
            encoder,
            replace,
        }) => {
            let saved = save(&store, &name, codec, encoder, &line, replace)?;
            anstream::println!("{saved}");
        }
        Some(SetsAction::Remove {
            name,
            codec,
            encoder,
        }) => anstream::println!("{}", remove(&store, &name, codec, encoder)?),
    }

    Ok(())
}

/// Each encoder's sets under the encoder's name, a set as its name and its
/// line. The CPU's encoders come first, and an encoder's sets in the order
/// they were first saved
fn render(sets: &SavedSets, th: &Theme) -> String {
    let mut out = String::new();
    for encoder in VideoEncoder::ALL {
        for codec in VideoCodec::ALL {
            let mut of_the_encoder = sets.of(codec, encoder).peekable();
            if of_the_encoder.peek().is_some() {
                let owner = owner_of_sets(codec, encoder);
                out.push_str(&format!("{}\n", th.paint(BOLD, owner)));
            }
            for set in of_the_encoder {
                out.push_str(&format!("{NAME_INDENT}{} · {}\n", set.name, line_of(set)));
            }
        }
    }
    if out.is_empty() {
        return "No saved sets. `encoder-sets save` saves one.\n".to_owned();
    }

    out
}

/// The parameters of `set` as a line of its encoder. A set of an encoder
/// that remuxkit has no table for shows each name with its value
fn line_of(set: &SavedSet) -> String {
    match table_of(set.codec, set.encoder) {
        Some(table) => write_line(table, &set.parameters),
        None => {
            let pairs = set.parameters.iter();
            let pairs: Vec<String> = pairs.map(|p| format!("{} {}", p.name, p.value)).collect();

            pairs.join(" ")
        }
    }
}

/// Saves `line` in `store` as the set named `name` of `encoder` for
/// `codec`, and says so. A set of that name is saved over only with
/// `replace`. Whether the encoder takes the line's parameters is asked when
/// an encode uses the set
fn save(
    store: &Store,
    name: &str,
    codec: VideoCodec,
    encoder: VideoEncoder,
    line: &str,
    replace: bool,
) -> anyhow::Result<String> {
    let Some(table) = table_of(codec, encoder) else {
        anyhow::bail!("{} does not encode {codec} in remuxkit", encoder.label());
    };
    let parameters =
        read_line(table, line).map_err(|error| anyhow::anyhow!(unread_line(line, &error)))?;
    let Some(set) = SavedSet::new(name, table, parameters) else {
        anyhow::bail!("a saved set needs a name");
    };
    let owner = owner_of_sets(codec, encoder);
    let name = set.name.clone();
    // an update moves a file that does not read aside. This read fails on
    // one first, so the sets in it stay where the user looks for them
    let held = store.read::<SavedSets>()?;
    anyhow::ensure!(
        replace || held.find(codec, encoder, &name).is_none(),
        "{owner} has a saved set \"{name}\" already. --replace saves over it"
    );

    let mut saved_over = false;
    store.update::<SavedSets>(|sets| saved_over = sets.save(set).is_some())?;

    Ok(match saved_over {
        true => format!("{owner}: saved over the set \"{name}\""),
        false => format!("{owner}: saved the set \"{name}\""),
    })
}

/// Removes the set named `name` of `encoder` for `codec` from `store`, and
/// says so. Fails when the encoder has no such set
fn remove(
    store: &Store,
    name: &str,
    codec: VideoCodec,
    encoder: VideoEncoder,
) -> anyhow::Result<String> {
    let sets: SavedSets = store.read()?;
    let Some(set) = sets.find(codec, encoder, name) else {
        anyhow::bail!(missing_set(&sets, codec, encoder, name));
    };
    store.update::<SavedSets>(|sets| {
        sets.remove(codec, encoder, name);
    })?;
    let owner = owner_of_sets(codec, encoder);

    Ok(format!("{owner}: removed the set \"{}\"", set.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEVC: VideoCodec = VideoCodec::Hevc;
    const AV1: VideoCodec = VideoCodec::Av1;
    const CPU: VideoEncoder = VideoEncoder::Cpu;
    const NVENC: VideoEncoder = VideoEncoder::Nvenc;

    /// A store in a folder of its own, which lasts as long as the first
    /// of the pair
    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("remuxkit"));

        (dir, store)
    }

    fn listed(store: &Store) -> String {
        render(&store.read().unwrap(), &Theme::plain())
    }

    /// What a save says, or why it fails
    fn said(saved: anyhow::Result<String>) -> String {
        saved.unwrap_or_else(|error| error.to_string())
    }

    #[test]
    fn sets_are_saved_listed_under_their_encoders_and_removed() {
        let (_dir, store) = store();
        assert_eq!(
            listed(&store),
            "No saved sets. `encoder-sets save` saves one.\n"
        );

        let film = "--preset slower --crf 17 --no-sao";
        let saved = save(&store, " film ", HEVC, CPU, film, false);
        assert_eq!(said(saved), "x265: saved the set \"film\"");
        let saved = save(&store, "fast", AV1, NVENC, "-preset p4 -cq 30", false);
        assert_eq!(said(saved), "NVENC for AV1: saved the set \"fast\"");
        // SVT-AV1's line is written back in the form it was given in
        let saved = save(&store, "grain", AV1, CPU, "preset=4 crf=28", false);
        assert_eq!(said(saved), "SVT-AV1: saved the set \"grain\"");
        let saved = save(&store, "grain, level 5.1", HEVC, CPU, "--crf 16", false);
        assert_eq!(said(saved), "x265: saved the set \"grain, level 5.1\"");

        assert_eq!(
            listed(&store),
            "\
x265
  film · --preset slower --crf 17 --no-sao
  grain, level 5.1 · --crf 16
SVT-AV1
  grain · --preset 4 --crf 28
NVENC for AV1
  fast · -preset p4 -cq 30
"
        );

        let removed = remove(&store, "film", HEVC, CPU).unwrap();
        assert_eq!(removed, "x265: removed the set \"film\"");
        let removed = remove(&store, "fast", AV1, NVENC).unwrap();
        assert_eq!(removed, "NVENC for AV1: removed the set \"fast\"");
        assert_eq!(
            listed(&store),
            "x265\n  grain, level 5.1 · --crf 16\nSVT-AV1\n  grain · --preset 4 --crf 28\n"
        );
    }

    #[test]
    fn a_set_is_saved_over_only_when_asked() {
        let (_dir, store) = store();
        save(&store, "film", HEVC, CPU, "--crf 17", false).unwrap();

        let again = save(&store, "film", HEVC, CPU, "--crf 20", false);
        assert_eq!(
            said(again),
            "x265 has a saved set \"film\" already. --replace saves over it"
        );
        assert_eq!(listed(&store), "x265\n  film · --crf 17\n");

        // another encoder's set of that name is no set of this one
        let other = save(&store, "film", HEVC, NVENC, "-cq 20", false);
        assert_eq!(said(other), "NVENC for HEVC: saved the set \"film\"");

        let over = save(&store, "film", HEVC, CPU, "--crf 20", true);
        assert_eq!(said(over), "x265: saved over the set \"film\"");
        let new = save(&store, "anime", HEVC, CPU, "--crf 19", true);
        assert_eq!(said(new), "x265: saved the set \"anime\"");
        assert_eq!(
            listed(&store),
            "x265\n  film · --crf 20\n  anime · --crf 19\nNVENC for HEVC\n  film · -cq 20\n"
        );
    }

    #[test]
    fn a_save_or_a_removal_that_cannot_be_done_says_why_and_writes_nothing() {
        let (_dir, store) = store();
        let failed = |saved: anyhow::Result<String>| saved.unwrap_err().to_string();

        let unread = save(&store, "film", HEVC, CPU, "--preset slow --crf", false);
        assert_eq!(
            failed(unread),
            "\"crf\" needs a value after it, at character 15 of the line"
        );
        let nameless = save(&store, "  ", HEVC, CPU, "--crf 17", false);
        assert_eq!(failed(nameless), "a saved set needs a name");
        let no_encoder = save(&store, "film", AV1, VideoEncoder::VideoToolbox, "", false);
        assert_eq!(
            failed(no_encoder),
            "VideoToolbox does not encode AV1 in remuxkit"
        );

        let none = remove(&store, "film", HEVC, CPU).unwrap_err();
        assert_eq!(none.to_string(), "x265 has no saved sets");
        assert!(!store.folder().exists());

        save(&store, "film", HEVC, CPU, "--crf 17", false).unwrap();
        save(&store, "anime", HEVC, CPU, "--crf 19", false).unwrap();
        let other = remove(&store, "grain", HEVC, CPU).unwrap_err();
        assert_eq!(
            other.to_string(),
            "x265 has no saved set \"grain\". Its sets are \"film\", \"anime\""
        );
        let of_another = remove(&store, "film", AV1, CPU).unwrap_err();
        assert_eq!(of_another.to_string(), "SVT-AV1 has no saved sets");
    }

    #[test]
    fn a_file_that_does_not_read_fails_a_save_and_a_removal_and_stays_as_it_is() {
        let (_dir, store) = store();
        let file = store.path_of::<SavedSets>();
        std::fs::create_dir_all(store.folder()).unwrap();
        // one set this remuxkit cannot read, beside one it can
        let content = r#"{"version": 1, "sets": [
            {"name": "film", "codec": "hevc", "encoder": "cpu", "saved_with": "x265 4.3",
             "parameters": [{"name": "crf", "value": "17"}]},
            {"name": "new", "codec": "hevc", "encoder": "unheard-of", "saved_with": "",
             "parameters": []}]}"#;
        std::fs::write(&file, content).unwrap();
        let says = format!("`{}` does not read: sets[1].encoder: ", file.display());

        let removed = remove(&store, "film", HEVC, CPU).unwrap_err();
        assert!(removed.to_string().starts_with(&says), "{removed}");
        for replace in [false, true] {
            let saved = save(&store, "other", HEVC, CPU, "--crf 20", replace).unwrap_err();
            assert!(saved.to_string().starts_with(&says), "{saved}");
        }

        assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
        let files: Vec<_> = std::fs::read_dir(store.folder()).unwrap().collect();
        assert_eq!(files.len(), 1, "{files:?}");
    }
}
