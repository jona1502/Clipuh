//! Shell actions: open a file with its default app, reveal it in Explorer.
//!
//! `open_path` and `reveal_in_folder` run the actual shell call on a
//! dedicated STA thread and return right after their checks. `ShellExecuteW`
//! and `SHOpenFolderAndSelectItems` pump window messages while they work;
//! called from a GPUI event handler they re-entered GPUI's window procedure
//! while the app state was borrowed and the app aborted ("RefCell already
//! borrowed" when opening a clip from the save notification). They are also
//! not awaited: a shell call may send messages to our own window, which must
//! keep pumping meanwhile. Failures of the shell call itself are logged.

use std::io::{Error, ErrorKind, Result};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use windows::Win32::Foundation::E_ABORT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IBindCtx,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FILEOPERATION_FLAGS, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOFX_EARLYFAILURE,
    FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IFileOperationProgressSink,
    IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName,
    SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HRESULT, PCWSTR, Ref, w};

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn not_found(path: &Path) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("{} does not exist", path.display()),
    )
}

/// A shell call for the worker thread.
#[derive(Debug, PartialEq, Eq)]
enum ShellJob {
    Open(PathBuf),
    Reveal(PathBuf),
}

/// Sends `job` to the shell worker (started on first use).
fn dispatch(job: ShellJob) -> Result<()> {
    static WORKER: OnceLock<Option<Mutex<Sender<ShellJob>>>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (sender, receiver) = channel::<ShellJob>();
        std::thread::Builder::new()
            .name("shell-actions".into())
            .spawn(move || {
                // The shell needs an STA with a message loop it can pump.
                let _apartment = StaApartment::init();
                while let Ok(job) = receiver.recv() {
                    let result = match &job {
                        ShellJob::Open(path) => execute_open(path),
                        ShellJob::Reveal(path) => execute_reveal(path),
                    };
                    if let Err(error) = result {
                        log::warn!("shell action failed: {error}");
                    }
                }
            })
            .ok()
            .map(|_| Mutex::new(sender))
    });
    let Some(sender) = worker else {
        return Err(Error::other("the shell helper thread could not be started"));
    };
    sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .send(job)
        .map_err(|_| Error::other("the shell helper thread stopped"))
}

/// Opens `path` (file or folder) with its default handler. Returns after
/// checking the path; the shell call runs on the shell worker thread.
pub fn open_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(not_found(path));
    }
    dispatch(ShellJob::Open(path.to_path_buf()))
}

fn execute_open(path: &Path) -> Result<()> {
    let wide = wide(path);
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call;
    // the other pointer arguments are null/None.
    let code = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    }
    .0 as isize;
    if code <= 32 {
        return Err(Error::other(format!(
            "could not open {} (shell error {code})",
            path.display()
        )));
    }
    Ok(())
}

/// Opens Explorer with `path` selected. If the file is gone but its folder
/// exists, opens the folder instead. Returns after checking the path; the
/// shell call runs on the shell worker thread.
pub fn reveal_in_folder(path: &Path) -> Result<()> {
    if !path.exists() {
        return match path.parent() {
            Some(dir) if dir.is_dir() => open_path(dir),
            _ => Err(not_found(path)),
        };
    }
    dispatch(ShellJob::Reveal(path.to_path_buf()))
}

fn execute_reveal(path: &Path) -> Result<()> {
    let wide = wide(path);
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated and outlives the call; `pidl` is a valid
    // out-pointer. On success the returned PIDL is ours to free.
    unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>, &mut pidl, 0, None) }
        .map_err(Error::other)?;
    // SAFETY: `pidl` is a valid absolute PIDL from SHParseDisplayName; a null
    // folder PIDL with one item means "select this absolute item".
    let res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
    // SAFETY: `pidl` was allocated by the shell with CoTaskMemAlloc and is not
    // used afterwards.
    unsafe { CoTaskMemFree(Some(pidl.cast_const().cast())) };
    res.map_err(Error::other)
}

/// Moves a file to the Windows Recycle Bin.
///
/// Never deletes permanently: where the file cannot be recycled (network
/// paths, a disabled Recycle Bin, a file too large for it) it is kept and
/// `ErrorKind::Unsupported` is returned.
/// Initializes an STA for the shell call; an existing incompatible apartment is
/// returned as an error. Call from an STA worker if the caller is MTA or must
/// remain responsive.
pub fn recycle_file(path: &Path) -> Result<()> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "path contains an interior NUL",
        ));
    }
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a file", path.display()),
        ));
    }

    let absolute_path = std::path::absolute(path)?;
    let wide: Vec<u16> = absolute_path.as_os_str().encode_wide().chain([0]).collect();

    let _apartment = StaApartment::init()?;
    // SAFETY: COM is initialized in an STA for this call, and the shell item
    // stays alive until PerformOperations returns.
    let item: IShellItem =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>) }
            .map_err(Error::other)?;
    // SAFETY: CoCreateInstance is called from the initialized STA above.
    let operation: IFileOperation = unsafe {
        CoCreateInstance(
            &FileOperation,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .map_err(Error::other)?;
    // SAFETY: all IFileOperation calls are made on the same STA that created it.
    unsafe { operation.SetOperationFlags(recycle_operation_flags()) }.map_err(Error::other)?;
    let refused = Arc::new(AtomicBool::new(false));
    let sink: IFileOperationProgressSink = RecycleOnly {
        refused: Arc::clone(&refused),
    }
    .into();
    // SAFETY: `item` and `sink` are live; this queues a single-item deletion.
    unsafe { operation.DeleteItem(&item, &sink) }.map_err(Error::other)?;
    // SAFETY: the operation remains live and is called on its creating STA.
    let performed = unsafe { operation.PerformOperations() };
    // Checked first: the refusal also surfaces as an error or an abort below.
    if refused.load(Ordering::Acquire) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "the Recycle Bin is not available for this file, so it was kept",
        ));
    }
    performed.map_err(Error::other)?;
    // SAFETY: the operation remains live and is called on its creating STA.
    if unsafe { operation.GetAnyOperationsAborted() }
        .map_err(Error::other)?
        .as_bool()
    {
        return Err(Error::new(
            ErrorKind::Interrupted,
            format!("recycling {} was aborted", path.display()),
        ));
    }
    Ok(())
}

fn recycle_operation_flags() -> FILEOPERATION_FLAGS {
    FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOFX_EARLYFAILURE | FOFX_RECYCLEONDELETE
}

/// Whether the shell will recycle the item of a `PreDeleteItem` call. Without
/// this flag it deletes permanently, despite `FOFX_RECYCLEONDELETE`.
fn will_recycle(transfer_flags: u32) -> bool {
    transfer_flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0
}

/// Vetoes every deletion that would bypass the Recycle Bin.
#[windows_core::implement(IFileOperationProgressSink)]
struct RecycleOnly {
    refused: Arc<AtomicBool>,
}

#[rustfmt::skip]
impl IFileOperationProgressSink_Impl for RecycleOnly_Impl {
    fn PreDeleteItem(&self, flags: u32, _: Ref<'_, IShellItem>) -> windows::core::Result<()> {
        if will_recycle(flags) {
            return Ok(());
        }
        self.refused.store(true, Ordering::Release);
        Err(E_ABORT.into())
    }

    fn StartOperations(&self) -> windows::core::Result<()> { Ok(()) }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> { Ok(()) }
    fn PreRenameItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> { Ok(()) }
    fn PostRenameItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<'_, IShellItem>) -> windows::core::Result<()> { Ok(()) }
    fn PreMoveItem(&self, _: u32, _: Ref<'_, IShellItem>, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> { Ok(()) }
    fn PostMoveItem(&self, _: u32, _: Ref<'_, IShellItem>, _: Ref<'_, IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<'_, IShellItem>) -> windows::core::Result<()> { Ok(()) }
    fn PreCopyItem(&self, _: u32, _: Ref<'_, IShellItem>, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> { Ok(()) }
    fn PostCopyItem(&self, _: u32, _: Ref<'_, IShellItem>, _: Ref<'_, IShellItem>, _: &PCWSTR, _: HRESULT, _: Ref<'_, IShellItem>) -> windows::core::Result<()> { Ok(()) }
    fn PostDeleteItem(&self, _: u32, _: Ref<'_, IShellItem>, _: HRESULT, _: Ref<'_, IShellItem>) -> windows::core::Result<()> { Ok(()) }
    fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> { Ok(()) }
    fn PostNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR, _: &PCWSTR, _: u32, _: HRESULT, _: Ref<'_, IShellItem>) -> windows::core::Result<()> { Ok(()) }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> { Ok(()) }
    fn ResetTimer(&self) -> windows::core::Result<()> { Ok(()) }
    fn PauseTimer(&self) -> windows::core::Result<()> { Ok(()) }
    fn ResumeTimer(&self) -> windows::core::Result<()> { Ok(()) }
}

struct StaApartment {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl StaApartment {
    fn init() -> Result<Self> {
        // SAFETY: no reserved pointer; Drop balances successful S_OK/S_FALSE
        // initialization on this same thread. A conflicting MTA is an error.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(Error::other)?;
        Ok(Self {
            _not_send: std::marker::PhantomData,
        })
    }
}

impl Drop for StaApartment {
    fn drop(&mut self) {
        // SAFETY: paired with successful STA initialization on this thread.
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_path_is_not_found() {
        let p = Path::new("Z:/definitely/missing/clip.mp4");
        assert_eq!(open_path(p).unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(reveal_in_folder(p).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn recycle_missing_path_is_not_found() {
        let p = Path::new("Z:/definitely/missing/clip.mp4");
        assert_eq!(recycle_file(p).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn recycle_rejects_directories() {
        let p = std::env::temp_dir();
        assert_eq!(
            recycle_file(&p).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn recycle_rejects_paths_with_interior_nuls() {
        let p = Path::new("C:\\temp\\bad\0path.txt");
        assert_eq!(recycle_file(p).unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn recycle_requires_the_native_recycle_flag() {
        let flags = recycle_operation_flags();
        assert_ne!(
            flags.0 & windows::Win32::UI::Shell::FOFX_RECYCLEONDELETE.0,
            0
        );
    }

    #[test]
    fn only_a_delete_flagged_for_recycling_is_allowed() {
        let recycle = TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32;
        assert!(will_recycle(recycle));
        assert!(will_recycle(recycle | 1));
        assert!(!will_recycle(0));
        assert!(!will_recycle(!recycle));
    }

    #[test]
    #[ignore = "moves a disposable file into the Windows Recycle Bin"]
    fn recycle_disposable_mp4_out_of_its_source_path() {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "clipper-platform-recycle-{}-{suffix}.mp4",
            std::process::id()
        ));
        std::fs::write(&path, b"temporary recycle test file").unwrap();

        let result = recycle_file(&path);
        let source_remains = path.exists();
        if source_remains {
            std::fs::remove_file(&path).unwrap();
        }

        result.unwrap();
        assert!(!source_remains, "recycled file remains at its source path");
    }

    /// A network path has no Recycle Bin: the shell would silently delete the
    /// file for good (and report success).
    #[test]
    #[ignore = "needs the local administrative share of the temp drive"]
    fn recycle_keeps_a_file_that_has_no_recycle_bin() {
        let path = std::env::temp_dir().join(format!(
            "clipper-platform-recycle-unc-{}.mp4",
            std::process::id()
        ));
        std::fs::write(&path, b"temporary recycle test file").unwrap();
        let text = path.to_string_lossy().replace('/', "\\");
        let unc = PathBuf::from(format!(r"\\localhost\{}${}", &text[..1], &text[2..]));
        assert!(unc.exists(), "{} is not reachable", unc.display());

        let result = recycle_file(&unc);
        let kept = path.exists();
        let _ = std::fs::remove_file(&path);

        assert!(kept, "permanently deleted; result: {result:?}");
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Unsupported);
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn missing_paths_fail_before_anything_is_dispatched() {
        let missing = std::env::temp_dir().join("clipuh-definitely-missing-file.mp4");
        assert_eq!(open_path(&missing).unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(
            reveal_in_folder(&missing.join("x")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }
}
