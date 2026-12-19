use remuxkit_core::encoder_parameters::{SavedSet, SavedSets};
use remuxkit_core::spec::{VideoCodec, VideoEncoder};
use remuxkit_core::store::{Store, StoreError};

/// The saved sets as the user's store holds them after a read or a change,
/// or a sentence that says why the store could not be read or changed
pub type Held = Result<SavedSets, String>;

/// The saved sets in the user's store
pub async fn read() -> Held {
    in_the_store(|store| store.read()).await
}

/// Keeps `set` in the user's store, in the place of its encoder's set of
/// the same name
pub async fn save(set: SavedSet) -> Held {
    in_the_store(move |store| save_in(store, set)).await
}

/// Takes the set named `name` of `encoder` for `codec` out of the user's
/// store
pub async fn remove(codec: VideoCodec, encoder: VideoEncoder, name: String) -> Held {
    in_the_store(move |store| remove_from(store, codec, encoder, &name)).await
}

/// What `work` gives of the user's store, done on a blocking thread
async fn in_the_store(
    work: impl FnOnce(&Store) -> Result<SavedSets, StoreError> + Send + 'static,
) -> Held {
    let done = tokio::task::spawn_blocking(move || work(&Store::open()?)).await;

    match done {
        Ok(held) => held.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Keeps `set` in `store`, and returns the sets the store then holds. A
/// store whose file does not read is left as it is: the sets in it stay
/// where the user looks for them
fn save_in(store: &Store, set: SavedSet) -> Result<SavedSets, StoreError> {
    // an update moves a file that does not read aside. This read fails on
    // one first
    store.read::<SavedSets>()?;
    let updated = store.update::<SavedSets>(|sets| {
        sets.save(set);
    })?;

    Ok(updated.document)
}

/// Takes the set named `name` of `encoder` for `codec` out of `store`, and
/// returns the sets the store then holds. A store whose file does not read
/// is left as it is
fn remove_from(
    store: &Store,
    codec: VideoCodec,
    encoder: VideoEncoder,
    name: &str,
) -> Result<SavedSets, StoreError> {
    store.read::<SavedSets>()?;
    let updated = store.update::<SavedSets>(|sets| {
        sets.remove(codec, encoder, name);
    })?;

    Ok(updated.document)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::encoder_parameters::{read_line, table_of};

    use super::*;

    const HEVC: VideoCodec = VideoCodec::Hevc;
    const CPU: VideoEncoder = VideoEncoder::Cpu;

    /// A set of `line` for x265, under `name`
    fn set(name: &str, line: &str) -> SavedSet {
        let table = table_of(HEVC, CPU).unwrap();
        let parameters = read_line(table, line).unwrap();

        SavedSet::new(name, table, parameters).unwrap()
    }

    fn names(sets: &SavedSets) -> Vec<&str> {
        sets.iter().map(|set| set.name.as_str()).collect()
    }

    #[test]
    fn a_saved_set_is_in_the_store_and_a_removed_one_is_not() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().join("remuxkit"));

        save_in(&store, set("grain", "--crf 17")).unwrap();
        let held = save_in(&store, set("fast", "--crf 24")).unwrap();
        assert_eq!(names(&held), ["grain", "fast"]);
        assert_eq!(store.read::<SavedSets>().unwrap(), held);

        let held = remove_from(&store, HEVC, CPU, "grain").unwrap();
        assert_eq!(names(&held), ["fast"]);
        assert_eq!(store.read::<SavedSets>().unwrap(), held);
    }

    #[test]
    fn a_set_saved_under_a_name_in_use_takes_that_sets_place() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().join("remuxkit"));
        save_in(&store, set("grain", "--crf 17")).unwrap();

        let held = save_in(&store, set("grain", "--crf 19")).unwrap();

        assert_eq!(names(&held), ["grain"]);
        let grain = held.find(HEVC, CPU, "grain").unwrap();
        assert_eq!(grain.parameters.value_of("crf"), Some("19"));
    }

    #[test]
    fn a_store_that_does_not_read_is_left_as_it_is() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().join("remuxkit"));
        std::fs::create_dir_all(store.folder()).unwrap();
        let file = store.path_of::<SavedSets>();
        std::fs::write(&file, "not a document").unwrap();

        assert!(save_in(&store, set("grain", "--crf 17")).is_err());
        assert!(remove_from(&store, HEVC, CPU, "grain").is_err());

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not a document");
        let files = std::fs::read_dir(store.folder()).unwrap().count();
        assert_eq!(files, 1, "no file was moved aside");
    }
}
