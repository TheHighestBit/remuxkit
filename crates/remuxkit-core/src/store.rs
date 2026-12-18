use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, thread};

use etcetera::base_strategy::{BaseStrategy, choose_native_strategy};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// The environment variable that names another folder for the store than
/// the platform's
pub const FOLDER_VARIABLE: &str = "REMUXKIT_CONFIG_DIR";

/// How many times a save tries to rename its new file over the old one.
/// Windows refuses the rename while another program has the old file open,
/// as a second remuxkit that reads it or a virus scanner does for a moment
const RENAME_TRIES: u32 = 20;

/// How long a save waits before it tries a refused rename again
const RENAME_PAUSE: Duration = Duration::from_millis(25);

/// A kind of state remuxkit keeps between its runs. The store holds each
/// as one JSON file. A document is a struct with named fields, none of
/// them `version`, which the store writes itself
pub trait Document: Default + Serialize + DeserializeOwned {
    /// The file's name without its extension: `encoder-sets`
    const NAME: &'static str;

    /// The version of the file's shape that this remuxkit reads and writes
    const VERSION: u32;
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(
        "This system names no folder for remuxkit's settings. The environment variable {} names one",
        FOLDER_VARIABLE
    )]
    NoFolder,

    #[error("`{}` cannot be read: {cause}", path.display())]
    Read { path: PathBuf, cause: io::Error },

    /// The file is no JSON, or no document of its kind. `cause` says where
    /// the read stopped
    #[error("`{}` does not read: {cause}", path.display())]
    Damaged { path: PathBuf, cause: String },

    /// The file's shape may be one this remuxkit cannot read, so it is
    /// neither read nor written
    #[error(
        "`{}` was saved by a newer remuxkit. Its version is {found}, and this remuxkit reads up to version {known}",
        path.display()
    )]
    Newer {
        path: PathBuf,
        found: u64,
        known: u32,
    },

    /// The file that was there before the save is still whole
    #[error("`{}` cannot be saved: {cause}", path.display())]
    Write { path: PathBuf, cause: io::Error },
}

/// What an update left in the store
#[derive(Debug, PartialEq, Eq)]
pub struct Updated<T> {
    /// The document as it was saved
    pub document: T,
    /// Where the file that was there went, when it did not read
    pub moved_aside: Option<PathBuf>,
}

/// The folder remuxkit keeps its state in, one user's
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    folder: PathBuf,
}

impl Store {
    /// The store in the folder `REMUXKIT_CONFIG_DIR` names, or else in the
    /// platform's folder for a user's settings. Nothing is read or made
    pub fn open() -> Result<Store, StoreError> {
        let folder = folder_of(env::var_os(FOLDER_VARIABLE), platform_folder)?;

        Ok(Store::at(folder))
    }

    /// The store in `folder`
    pub fn at(folder: PathBuf) -> Store {
        Store { folder }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The file of the document of kind `T`, whether it is there or not
    pub fn path_of<T: Document>(&self) -> PathBuf {
        self.folder.join(format!("{}.json", T::NAME))
    }

    /// The document of kind `T` as it was last saved. One that was never
    /// saved reads as its default. A read makes no folder and no file
    pub fn read<T: Document>(&self) -> Result<T, StoreError> {
        let path = self.path_of::<T>();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
            Err(cause) => return Err(StoreError::Read { path, cause }),
        };

        parse(&bytes, path)
    }

    /// Reads the document of kind `T` anew, applies `change` and saves the
    /// result. So a save keeps what another running remuxkit saved before
    /// it. A file that does not read is moved aside first, and `change`
    /// then starts from the default. A file of a newer version fails the
    /// update and stays as it is.
    ///
    /// The save writes a new file beside the old one and renames it over
    /// the old one. A save that fails leaves the old file whole
    pub fn update<T: Document>(
        &self,
        change: impl FnOnce(&mut T),
    ) -> Result<Updated<T>, StoreError> {
        let (mut document, moved_aside) = match self.read::<T>() {
            Ok(document) => (document, None),
            Err(StoreError::Damaged { path, .. }) => {
                let aside = self.move_aside::<T>(&path);
                let aside = aside.map_err(|cause| StoreError::Write { path, cause })?;

                (T::default(), Some(aside))
            }
            Err(error) => return Err(error),
        };
        change(&mut document);
        let path = self.path_of::<T>();
        self.save(&document, &path)
            .map_err(|cause| StoreError::Write { path, cause })?;

        Ok(Updated {
            document,
            moved_aside,
        })
    }

    /// Renames the file at `path`, of kind `T`, to the first free name of
    /// `encoder-sets.unreadable-1.json`, `encoder-sets.unreadable-2.json`
    /// and so on. An earlier file moved aside stays
    fn move_aside<T: Document>(&self, path: &Path) -> io::Result<PathBuf> {
        let mut number = 1u32;
        loop {
            let name = format!("{}.unreadable-{number}.json", T::NAME);
            let aside = self.folder.join(name);
            if !aside.try_exists()? {
                fs::rename(path, &aside)?;

                return Ok(aside);
            }

            number += 1;
        }
    }

    /// Writes `document` to a new file in the store's folder, has the
    /// system put it on the disk, and renames it to `path`. Makes the
    /// folder first. On Windows a refused rename is tried again, up to
    /// `RENAME_TRIES` times
    fn save<T: Document>(&self, document: &T, path: &Path) -> io::Result<()> {
        let versioned = Versioned {
            version: T::VERSION,
            document,
        };
        let mut text = serde_json::to_string_pretty(&versioned)?;
        text.push('\n');

        fs::create_dir_all(&self.folder)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.folder)?;
        file.write_all(text.as_bytes())?;
        file.as_file().sync_all()?;

        let mut tries = 1;
        loop {
            let failed = match file.persist(path) {
                Ok(_) => return Ok(()),
                Err(failed) => failed,
            };
            let held = cfg!(windows) && failed.error.kind() == io::ErrorKind::PermissionDenied;
            if !held || tries == RENAME_TRIES {
                return Err(failed.error);
            }

            file = failed.file;
            tries += 1;
            thread::sleep(RENAME_PAUSE);
        }
    }
}

/// A document as its file holds it: the version, then the document's own
/// fields
#[derive(Serialize)]
struct Versioned<'a, T> {
    version: u32,
    #[serde(flatten)]
    document: &'a T,
}

/// The document of kind `T` that `bytes`, the content of the file at
/// `path`, hold. The version is read on its own first, since a newer
/// file's other fields may not read
fn parse<T: Document>(bytes: &[u8], path: PathBuf) -> Result<T, StoreError> {
    let fields: Result<serde_json::Map<String, serde_json::Value>, _> =
        serde_json::from_slice(bytes);
    let mut fields = match fields {
        Ok(fields) => fields,
        Err(error) => {
            let cause = error.to_string();
            return Err(StoreError::Damaged { path, cause });
        }
    };
    let version = fields.remove("version");
    let Some(found) = version.as_ref().and_then(serde_json::Value::as_u64) else {
        let cause = "it has no version number".to_owned();
        return Err(StoreError::Damaged { path, cause });
    };
    if found > u64::from(T::VERSION) {
        let known = T::VERSION;
        return Err(StoreError::Newer { path, found, known });
    }

    serde_path_to_error::deserialize(serde_json::Value::Object(fields)).map_err(|error| {
        let cause = error.to_string();
        StoreError::Damaged { path, cause }
    })
}

/// The store's folder. That is `named`, the value of `REMUXKIT_CONFIG_DIR`,
/// or else the folder `platform` gives. An empty value names no folder
fn folder_of(
    named: Option<OsString>,
    platform: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, StoreError> {
    let named = named.filter(|named| !named.is_empty()).map(PathBuf::from);

    named.or_else(platform).ok_or(StoreError::NoFolder)
}

/// remuxkit's folder among a user's settings: `%APPDATA%\remuxkit` on
/// Windows, `$XDG_CONFIG_HOME/remuxkit` or `~/.config/remuxkit` on Linux,
/// `~/Library/Application Support/remuxkit` on macOS. `None` where the
/// system names no home folder for the user
fn platform_folder() -> Option<PathBuf> {
    let folders = choose_native_strategy().ok()?;
    // macOS keeps a program's own files in Application Support, which is
    // its data folder. Its settings folder, Preferences, is for the
    // property lists the system itself writes
    let settings = match cfg!(target_os = "macos") {
        true => folders.data_dir(),
        false => folders.config_dir(),
    };

    Some(settings.join("remuxkit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Shelf {
        books: Vec<String>,
    }

    impl Document for Shelf {
        const NAME: &'static str = "shelf";
        const VERSION: u32 = 2;
    }

    fn shelf(books: &[&str]) -> Shelf {
        Shelf {
            books: books.iter().map(|book| (*book).to_owned()).collect(),
        }
    }

    /// A store in a folder that is yet to be made, inside `parent`
    fn store_in(parent: &tempfile::TempDir) -> Store {
        Store::at(parent.path().join("state"))
    }

    fn add(book: &str) -> impl FnOnce(&mut Shelf) {
        let book = book.to_owned();
        move |shelf| shelf.books.push(book)
    }

    /// The names of the files in the store's folder, sorted
    fn files_of(store: &Store) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(store.folder())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();

        names
    }

    #[test]
    fn a_document_that_was_never_saved_reads_as_its_default_and_makes_no_folder() {
        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);

        assert_eq!(store.read::<Shelf>().unwrap(), Shelf::default());
        assert!(!store.folder().exists());
    }

    #[test]
    fn an_update_saves_the_document_for_a_later_read() {
        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);

        let updated = store.update(add("first")).unwrap();
        assert_eq!(
            updated,
            Updated {
                document: shelf(&["first"]),
                moved_aside: None
            }
        );
        store.update(add("second")).unwrap();

        let reopened = store_in(&parent);
        assert_eq!(
            reopened.read::<Shelf>().unwrap(),
            shelf(&["first", "second"])
        );
        // no file of the save's own is left beside the document
        assert_eq!(files_of(&store), ["shelf.json"]);
    }

    #[test]
    fn an_update_keeps_what_another_remuxkit_saved_since_the_last_read() {
        let parent = tempfile::tempdir().unwrap();
        let (one, other) = (store_in(&parent), store_in(&parent));
        one.update(add("first")).unwrap();
        assert_eq!(other.read::<Shelf>().unwrap(), shelf(&["first"]));

        one.update(add("second")).unwrap();
        let updated = other.update(add("third")).unwrap();
        assert_eq!(updated.document, shelf(&["first", "second", "third"]));
    }

    #[test]
    fn a_saved_file_holds_its_version_ahead_of_the_documents_fields() {
        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);
        store.update(add("first")).unwrap();

        let path = store.path_of::<Shelf>();
        assert_eq!(path, parent.path().join("state").join("shelf.json"));
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "{\n  \"version\": 2,\n  \"books\": [\n    \"first\"\n  ]\n}\n"
        );
    }

    #[test]
    fn a_file_of_an_older_version_reads() {
        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);
        fs::create_dir(store.folder()).unwrap();
        fs::write(
            store.path_of::<Shelf>(),
            r#"{"books": ["first"], "version": 1}"#,
        )
        .unwrap();

        assert_eq!(store.read::<Shelf>().unwrap(), shelf(&["first"]));
    }

    #[test]
    fn a_file_that_does_not_read_is_reported_with_the_cause_and_left_alone() {
        let damaged = [
            ("", "EOF while parsing a value at line 1 column 0"),
            (
                "{\"version\": 2, \"books\": [",
                "EOF while parsing a list at line 1 column 25",
            ),
            (
                "[]",
                "invalid type: sequence, expected a map at line 1 column 0",
            ),
            ("{\"books\": []}", "it has no version number"),
            (
                "{\"version\": \"2\", \"books\": []}",
                "it has no version number",
            ),
            (
                "{\"version\": 2, \"books\": [\"first\", 7]}",
                "books[1]: invalid type: integer `7`, expected a string",
            ),
            ("{\"version\": 2}", "missing field `books`"),
        ];
        for (content, cause) in damaged {
            let parent = tempfile::tempdir().unwrap();
            let store = store_in(&parent);
            let path = store.path_of::<Shelf>();
            fs::create_dir(store.folder()).unwrap();
            fs::write(&path, content).unwrap();

            let error = store.read::<Shelf>().unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("`{}` does not read: {cause}", path.display()),
                "{content}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
            assert_eq!(files_of(&store), ["shelf.json"]);
        }
    }

    #[test]
    fn an_update_moves_a_file_that_does_not_read_aside_and_starts_anew() {
        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);
        let path = store.path_of::<Shelf>();
        fs::create_dir(store.folder()).unwrap();
        fs::write(&path, "not a shelf").unwrap();

        let updated = store.update(add("first")).unwrap();
        let aside = store.folder().join("shelf.unreadable-1.json");
        assert_eq!(
            updated,
            Updated {
                document: shelf(&["first"]),
                moved_aside: Some(aside.clone())
            }
        );
        assert_eq!(fs::read_to_string(&aside).unwrap(), "not a shelf");
        assert_eq!(store.read::<Shelf>().unwrap(), shelf(&["first"]));

        // a second file that does not read leaves the first one aside
        fs::write(&path, "not a shelf either").unwrap();
        let updated = store.update(add("second")).unwrap();
        let second_aside = store.folder().join("shelf.unreadable-2.json");
        assert_eq!(updated.moved_aside, Some(second_aside.clone()));
        assert_eq!(fs::read_to_string(&aside).unwrap(), "not a shelf");
        assert_eq!(
            fs::read_to_string(&second_aside).unwrap(),
            "not a shelf either"
        );
        assert_eq!(store.read::<Shelf>().unwrap(), shelf(&["second"]));
    }

    #[test]
    fn a_file_of_a_newer_version_is_neither_read_nor_written() {
        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);
        let path = store.path_of::<Shelf>();
        // a shape this version cannot read
        let newer = r#"{"version": 3, "books": {"first": 1}}"#;
        fs::create_dir(store.folder()).unwrap();
        fs::write(&path, newer).unwrap();

        let says = format!(
            "`{}` was saved by a newer remuxkit. Its version is 3, and this remuxkit reads up to version 2",
            path.display()
        );
        assert_eq!(store.read::<Shelf>().unwrap_err().to_string(), says);
        assert_eq!(store.update(add("first")).unwrap_err().to_string(), says);
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
        assert_eq!(files_of(&store), ["shelf.json"]);
    }

    #[test]
    fn a_save_whose_folder_cannot_be_made_fails() {
        let parent = tempfile::tempdir().unwrap();
        let in_the_way = parent.path().join("state");
        fs::write(&in_the_way, "a file where the folder would be").unwrap();
        let store = Store::at(in_the_way.join("inside"));

        let error = store.update(add("first")).unwrap_err();
        assert!(matches!(error, StoreError::Write { .. }), "{error:?}");
    }

    /// Another program that holds the file open without sharing its
    /// deletion keeps Windows from renaming the new file over it
    #[cfg(windows)]
    #[test]
    fn a_save_over_a_file_another_program_holds_fails_and_leaves_the_file() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 1;

        let parent = tempfile::tempdir().unwrap();
        let store = store_in(&parent);
        store.update(add("first")).unwrap();
        let path = store.path_of::<Shelf>();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();

        let error = store.update(add("second")).unwrap_err().to_string();
        let says = format!("`{}` cannot be saved: ", path.display());
        assert!(error.starts_with(&says), "{error}");
        assert_eq!(store.read::<Shelf>().unwrap(), shelf(&["first"]));
        assert_eq!(files_of(&store), ["shelf.json"]);

        drop(held);
        store.update(add("second")).unwrap();
        assert_eq!(store.read::<Shelf>().unwrap(), shelf(&["first", "second"]));
    }

    #[test]
    fn the_named_folder_holds_over_the_platforms() {
        let platform = || Some(PathBuf::from("platform"));
        let none = || None;

        let named = folder_of(Some("named".into()), platform).unwrap();
        assert_eq!(named, PathBuf::from("named"));
        assert_eq!(
            folder_of(None, platform).unwrap(),
            PathBuf::from("platform")
        );
        // an empty value names no folder
        assert_eq!(
            folder_of(Some(OsString::new()), platform).unwrap(),
            PathBuf::from("platform")
        );
        assert!(matches!(folder_of(None, none), Err(StoreError::NoFolder)));
    }

    #[test]
    fn the_platforms_folder_is_remuxkits_own_among_the_users_settings() {
        let folder = platform_folder().unwrap();
        assert!(folder.is_absolute(), "{folder:?}");
        assert!(folder.ends_with("remuxkit"), "{folder:?}");
        if cfg!(target_os = "macos") {
            let own = "Library/Application Support/remuxkit";
            assert!(folder.ends_with(own), "{folder:?}");
        }
    }
}
