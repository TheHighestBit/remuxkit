use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use iced::futures::channel::mpsc::UnboundedSender;
use iced::window::Window;
use iced::window::raw_window_handle::RawWindowHandle;
use windows::Win32::Foundation::{HWND, POINTL};
use windows::Win32::System::Com::{
    CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{
    DragQueryFileW, HDROP, IShellItemArray, SHCreateShellItemArrayFromDataObject, SIGDN_FILESYSPATH,
};
use windows::core::{Ref, Result, implement};

use crate::files;

/// What a drag of files does at the window
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDrag {
    Over,
    /// The drag left without a drop
    Left,
    /// One file or folder of a drop
    Dropped(PathBuf),
}

/// Puts a drop target on `window` in place of winit's, and sends what it
/// sees to `drags`. winit reads a drag's file list alone. Windows gives no
/// file list for a path of more than 260 characters on a drive without
/// short names. Call it on the window's thread
pub fn replace_drop_target(window: &dyn Window, drags: UnboundedSender<FileDrag>) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let window = HWND(handle.hwnd.get() as *mut _);
    let target: IDropTarget = DropTarget {
        drags,
        files_over: Cell::new(false),
    }
    .into();

    // SAFETY: `window` is a live window of this thread. winit initialised
    // OLE on the thread before it registered its own target
    unsafe {
        // a window takes one target, so winit's goes first
        let _ = RevokeDragDrop(window);
        let _ = RegisterDragDrop(window, &target);
    }
}

#[implement(IDropTarget)]
struct DropTarget {
    drags: UnboundedSender<FileDrag>,
    /// Whether the drag over the window carries files
    files_over: Cell<bool>,
}

impl DropTarget {
    fn send(&self, drag: FileDrag) {
        // no one listens once the app is gone
        let _ = self.drags.unbounded_send(drag);
    }

    /// Tells the drag's source what a drop here would do
    fn answer(&self, effect: *mut DROPEFFECT) {
        let copy_or_none = if self.files_over.get() {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };

        // SAFETY: OLE passes the place it reads the effect from
        if let Some(effect) = unsafe { effect.as_mut() } {
            *effect = copy_or_none;
        }
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let files = data
            .as_ref()
            .is_some_and(|data| !dragged_paths(data).is_empty());
        self.files_over.set(files);
        if files {
            self.send(FileDrag::Over);
        }
        self.answer(effect);

        Ok(())
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        _at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.answer(effect);

        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        if self.files_over.replace(false) {
            self.send(FileDrag::Left);
        }

        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let paths = data.as_ref().map(dragged_paths).unwrap_or_default();
        let were_over = self.files_over.replace(!paths.is_empty());
        self.answer(effect);
        self.files_over.set(false);

        if paths.is_empty() && were_over {
            self.send(FileDrag::Left);
        }
        for path in paths {
            self.send(FileDrag::Dropped(path));
        }

        Ok(())
    }
}

/// The files and folders a drag carries. The file list is read first, as
/// winit reads it. Windows gives no file list for a path of more than 260
/// characters on a drive without short names. The paths of the drag's
/// shell items stand in for the list then
fn dragged_paths(data: &IDataObject) -> Vec<PathBuf> {
    let listed = listed_paths(data);
    if listed.is_empty() {
        item_paths(data)
    } else {
        listed
    }
}

/// The paths of the drag's file list; none where it gives no list
fn listed_paths(data: &IDataObject) -> Vec<PathBuf> {
    let file_list = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };

    // SAFETY: a medium asked for as `TYMED_HGLOBAL` holds a global handle,
    // which is the file list `DragQueryFileW` reads. The medium is released
    // after the last read
    unsafe {
        let Ok(mut medium) = data.GetData(&file_list) else {
            return Vec::new();
        };
        let list = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(list, u32::MAX, None);
        let paths = (0..count)
            .map(|index| {
                let length = DragQueryFileW(list, index, None) as usize;
                let mut name = vec![0; length + 1];
                let written = DragQueryFileW(list, index, Some(&mut name)) as usize;

                PathBuf::from(OsString::from_wide(&name[..written]))
            })
            .collect();
        ReleaseStgMedium(&mut medium);

        paths
    }
}

/// The file system paths of the drag's shell items. An item that is no
/// file or folder has none and is left out
fn item_paths(data: &IDataObject) -> Vec<PathBuf> {
    // SAFETY: the shell allocates each name, and it is freed after it is
    // copied
    unsafe {
        let Ok(items) = SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(data) else {
            return Vec::new();
        };

        (0..items.GetCount().unwrap_or(0))
            .filter_map(|index| {
                let item = items.GetItemAt(index).ok()?;
                let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
                let path = PathBuf::from(OsString::from_wide(name.as_wide()));
                CoTaskMemFree(Some(name.0.cast_const().cast()));

                Some(files::without_verbatim_prefix(path))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use iced::futures::channel::mpsc;
    use windows::Win32::Foundation::{DV_E_FORMATETC, ERROR_INSUFFICIENT_BUFFER};
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, IAdviseSink, IDataObject_Impl, IEnumFORMATETC,
        IEnumSTATDATA, STGMEDIUM,
    };
    use windows::Win32::UI::Shell::{
        BHID_DataObject, ILFree, SHCreateShellItemArrayFromIDLists, SHParseDisplayName,
    };
    use windows::core::{BOOL, HRESULT, HSTRING};

    use super::*;

    /// A drag's data that gives no file list, as Windows gives none for a
    /// path of more than 260 characters on a drive without short names
    #[implement(IDataObject)]
    struct WithoutFileList(IDataObject);

    impl WithoutFileList {
        fn is_file_list(format: *const FORMATETC) -> bool {
            // SAFETY: the caller passes a format
            unsafe { format.as_ref() }.is_some_and(|format| format.cfFormat == CF_HDROP.0)
        }
    }

    // SAFETY, for every call below: the pointers are the caller's own,
    // handed on as they came
    #[allow(non_snake_case)]
    impl IDataObject_Impl for WithoutFileList_Impl {
        fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
            if WithoutFileList::is_file_list(format) {
                Err(ERROR_INSUFFICIENT_BUFFER.into())
            } else {
                unsafe { self.0.GetData(format) }
            }
        }

        fn GetDataHere(&self, format: *const FORMATETC, medium: *mut STGMEDIUM) -> Result<()> {
            unsafe { self.0.GetDataHere(format, medium) }
        }

        fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
            unsafe { self.0.QueryGetData(format) }
        }

        fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
            DV_E_FORMATETC
        }

        fn SetData(
            &self,
            format: *const FORMATETC,
            medium: *const STGMEDIUM,
            release: BOOL,
        ) -> Result<()> {
            unsafe { self.0.SetData(format, medium, release.as_bool()) }
        }

        fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
            unsafe { self.0.EnumFormatEtc(direction) }
        }

        fn DAdvise(
            &self,
            format: *const FORMATETC,
            flags: u32,
            sink: Ref<IAdviseSink>,
        ) -> Result<u32> {
            unsafe { self.0.DAdvise(format, flags, sink.as_ref()) }
        }

        fn DUnadvise(&self, connection: u32) -> Result<()> {
            unsafe { self.0.DUnadvise(connection) }
        }

        fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
            unsafe { self.0.EnumDAdvise() }
        }
    }

    /// The data of a drag of `paths` out of a folder window
    fn drag_of(paths: &[&Path]) -> IDataObject {
        // SAFETY: each ID list the shell allocates is freed once the item
        // array holds its copy
        unsafe {
            // every test runs on a thread of its own
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

            let ids: Vec<_> = paths
                .iter()
                .map(|path| {
                    let mut id = std::ptr::null_mut();
                    SHParseDisplayName(&HSTRING::from(*path), None, &mut id, 0, None)
                        .expect("the shell finds the file");

                    id.cast_const()
                })
                .collect();
            let items = SHCreateShellItemArrayFromIDLists(&ids).expect("an item array");
            for id in ids {
                ILFree(Some(id));
            }

            items
                .BindToHandler(None, &BHID_DataObject)
                .expect("the items' data object")
        }
    }

    fn short_named_file(dir: &Path) -> PathBuf {
        let file = dir.join("short.mkv");
        fs::write(&file, b"").unwrap();

        file
    }

    /// A file under `dir` whose path has more than 260 characters
    fn long_named_file(dir: &Path) -> PathBuf {
        let folder = dir.join("f".repeat(120)).join("g".repeat(120));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("{}.mkv", "h".repeat(60)));
        fs::write(&file, b"").unwrap();
        assert!(file.as_os_str().len() > 260);

        file
    }

    /// Whether `read` is `file`, without the prefix of a long path
    fn is_plain_path_of(read: &Path, file: &Path) -> bool {
        !read.as_os_str().to_string_lossy().starts_with(r"\\?\")
            && fs::canonicalize(read).unwrap() == fs::canonicalize(file).unwrap()
    }

    #[test]
    fn a_dragged_file_with_a_short_path_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = short_named_file(dir.path());

        let read = dragged_paths(&drag_of(&[&file]));

        assert_eq!(read.len(), 1);
        assert!(is_plain_path_of(&read[0], &file), "{read:?}");
    }

    #[test]
    fn a_dragged_file_with_a_path_of_more_than_260_characters_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = long_named_file(dir.path());

        let read = dragged_paths(&drag_of(&[&file]));

        assert_eq!(read.len(), 1);
        assert!(is_plain_path_of(&read[0], &file), "{read:?}");
    }

    #[test]
    fn a_drag_that_gives_no_file_list_is_read_from_its_items() {
        let dir = tempfile::tempdir().unwrap();
        let file = long_named_file(dir.path());
        let drag: IDataObject = WithoutFileList(drag_of(&[&file])).into();

        assert_eq!(listed_paths(&drag), Vec::<PathBuf>::new(), "no file list");
        let read = dragged_paths(&drag);

        assert_eq!(read.len(), 1);
        assert!(is_plain_path_of(&read[0], &file), "{read:?}");
    }

    #[test]
    fn a_drag_of_a_long_and_a_short_path_gives_both() {
        let dir = tempfile::tempdir().unwrap();
        let short = short_named_file(dir.path());
        let long = long_named_file(dir.path());

        let read = dragged_paths(&drag_of(&[&short, &long]));

        assert_eq!(read.len(), 2, "{read:?}");
        assert!(is_plain_path_of(&read[0], &short), "{read:?}");
        assert!(is_plain_path_of(&read[1], &long), "{read:?}");
    }

    #[test]
    fn the_target_says_when_files_are_over_the_window_and_gives_a_drops_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = long_named_file(dir.path());
        let drag = drag_of(&[&file]);
        let (drags, mut received) = mpsc::unbounded();
        let target: IDropTarget = DropTarget {
            drags,
            files_over: Cell::new(false),
        }
        .into();
        let mut next = || received.try_recv().ok();
        let keys = MODIFIERKEYS_FLAGS(0);
        let at = POINTL::default();

        // SAFETY: the effect outlives each call
        unsafe {
            let mut effect = DROPEFFECT_NONE;
            target.DragEnter(&drag, keys, at, &mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
            assert_eq!(next(), Some(FileDrag::Over));

            target.DragLeave().unwrap();
            assert_eq!(next(), Some(FileDrag::Left));

            target.DragEnter(&drag, keys, at, &mut effect).unwrap();
            assert_eq!(next(), Some(FileDrag::Over));
            target.Drop(&drag, keys, at, &mut effect).unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
        }

        let Some(FileDrag::Dropped(dropped)) = next() else {
            panic!("the drop gives a path");
        };
        assert!(is_plain_path_of(&dropped, &file), "{dropped:?}");
        assert_eq!(next(), None, "a drop is no drag that left");
    }
}
