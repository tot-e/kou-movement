use std::{
    ffi::{OsStr, c_void},
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        Condvar, Mutex,
        atomic::{
            AtomicBool, AtomicU8, AtomicU64, AtomicUsize,
            Ordering::{Acquire, Relaxed, Release},
        },
    },
    time::{SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::*;

pub fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Copy,
    Move,
}

#[derive(Clone, Copy, Default)]
pub struct Options {
    pub flags: u32,
    pub workers: usize,
    pub io_size: u32,
}

#[derive(Clone, Copy)]
pub enum Answer {
    Overwrite,
    Rename,
    Skip,
    Retry,
    Cancel,
}

pub enum Issue<'a> {
    Conflict(&'a Path, bool),
    Error(&'a io::Error),
}
pub type Ask<'a> = dyn Fn(Issue<'_>) -> Answer + Sync + 'a;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TransferPhase {
    Inspecting,
    Enumerating,
    CreatingFolders,
    Copying,
    Finalizing,
    RemovingSource,
}

#[derive(Default)]
pub struct Control {
    state: Mutex<(bool, bool)>,
    wake: Condvar,
    phase: AtomicU8,
    phase_done: AtomicUsize,
    phase_total: AtomicUsize,
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub files_done: AtomicUsize,
    pub files_total: AtomicUsize,
    pub skipped: AtomicBool,
    pub items_processed: AtomicUsize,
    pub items_skipped: AtomicUsize,
}

impl Control {
    pub fn phase_progress(&self) -> (TransferPhase, usize, usize) {
        use TransferPhase::*;
        let phase = self.phase.load(Acquire);
        let phase = match phase {
            phase if phase == Enumerating as u8 => Enumerating,
            phase if phase == CreatingFolders as u8 => CreatingFolders,
            phase if phase == Copying as u8 => Copying,
            phase if phase == Finalizing as u8 => Finalizing,
            phase if phase == RemovingSource as u8 => RemovingSource,
            _ => Inspecting,
        };
        let (done, total) = if phase == Copying {
            (&self.files_done, &self.files_total)
        } else {
            (&self.phase_done, &self.phase_total)
        };
        (phase, done.load(Relaxed), total.load(Relaxed))
    }

    fn begin_phase(&self, phase: TransferPhase, total: usize) {
        self.phase_done.store(0, Relaxed);
        self.phase_total.store(total, Relaxed);
        self.phase.store(phase as u8, Release);
    }

    fn finish_phase_entry(&self) {
        self.phase_done.fetch_add(1, Relaxed);
    }
    pub fn pause(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        state.0 = !state.0;
        self.wake.notify_all();
        state.0
    }
    pub fn cancel(&self) {
        self.state.lock().unwrap().1 = true;
        self.wake.notify_all();
    }
    fn check(&self) -> io::Result<()> {
        let state = self
            .wake
            .wait_while(self.state.lock().unwrap(), |s| s.0 && !s.1)
            .unwrap();
        if state.1 {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        Ok(())
    }
}

struct Progress<'a> {
    ctl: &'a Control,
    current: AtomicU64,
    length: u64,
}

unsafe extern "system" fn progress(
    message: *const COPYFILE2_MESSAGE,
    context: *const c_void,
) -> i32 {
    let state = unsafe { &*context.cast::<Progress>() };
    if state.ctl.check().is_err() {
        return COPYFILE2_PROGRESS_CANCEL;
    }
    let message = unsafe { &*message };
    if message.Type == COPYFILE2_CALLBACK_CHUNK_FINISHED {
        let bytes =
            unsafe { message.Info.ChunkFinished.uliTotalBytesTransferred }.min(state.length);
        let previous = state.current.fetch_max(bytes, Relaxed);
        state
            .ctl
            .done
            .fetch_add(bytes.saturating_sub(previous), Relaxed);
    }
    COPYFILE2_PROGRESS_CONTINUE
}

fn copy(
    source: &Path,
    dest: &Path,
    length: u64,
    options: Options,
    ctl: &Control,
) -> io::Result<()> {
    let state = Progress {
        ctl,
        current: AtomicU64::new(0),
        length,
    };
    let params = COPYFILE2_EXTENDED_PARAMETERS {
        dwSize: size_of::<COPYFILE2_EXTENDED_PARAMETERS>() as u32,
        dwCopyFlags: COPY_FILE_FAIL_IF_EXISTS | options.flags,
        pfCancel: null_mut(),
        pProgressRoutine: Some(progress),
        pvCallbackContext: (&raw const state).cast_mut().cast(),
    };
    let source = wide(source);
    let dest = wide(dest);
    let result = unsafe {
        if options.io_size == 0 {
            CopyFile2(source.as_ptr(), dest.as_ptr(), &params)
        } else {
            let extended = COPYFILE2_EXTENDED_PARAMETERS_V2 {
                dwSize: size_of::<COPYFILE2_EXTENDED_PARAMETERS_V2>() as u32,
                dwCopyFlags: params.dwCopyFlags,
                pProgressRoutine: params.pProgressRoutine,
                pvCallbackContext: params.pvCallbackContext,
                ioDesiredSize: options.io_size,
                ..Default::default()
            };
            CopyFile2(source.as_ptr(), dest.as_ptr(), (&raw const extended).cast())
        }
    };
    let reported = state.current.load(Relaxed);
    if result < 0 {
        ctl.done.fetch_sub(reported, Relaxed);
        return Err(if (result as u32 >> 16) == 0x8007 {
            io::Error::from_raw_os_error(result & 0xffff)
        } else {
            io::Error::other(format!("CopyFile2 HRESULT {result:#010x}"))
        });
    }
    ctl.done.fetch_add(length - reported, Relaxed);
    Ok(())
}

fn rename(source: &Path, dest: &Path, replace: bool) -> io::Result<()> {
    let flags = if replace {
        MOVEFILE_REPLACE_EXISTING
    } else {
        0
    };
    if unsafe { MoveFileExW(wide(source).as_ptr(), wide(dest).as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn volume_root(path: &Path) -> Option<Vec<u16>> {
    let mut buffer = vec![0; 32768];
    if unsafe {
        GetVolumePathNameW(
            wide(path).as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    } == 0
    {
        return None;
    }
    buffer.truncate(buffer.iter().position(|&unit| unit == 0)?);
    Some(buffer)
}

fn optional_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn require_regular(meta: &Metadata) -> io::Result<()> {
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "Reparse point requires a same-volume move",
        ));
    }
    Ok(())
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.as_os_str().to_string_lossy().to_uppercase()
        == right.as_os_str().to_string_lossy().to_uppercase()
}

struct Target {
    path: PathBuf,
    replace: bool,
}

fn target(
    source: &Path,
    folder: &Path,
    meta: &Metadata,
    ask: &Ask<'_>,
) -> io::Result<Option<Target>> {
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("Cannot transfer a volume root"))?;
    let path = folder.join(name);
    let Some(existing) = optional_metadata(&path)? else {
        return Ok(Some(Target {
            path,
            replace: false,
        }));
    };
    let can_replace = !meta.is_dir()
        && !existing.is_dir()
        && existing.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        && !same_path(source, &path);
    match ask(Issue::Conflict(&path, can_replace)) {
        Answer::Overwrite if can_replace => Ok(Some(Target {
            path,
            replace: true,
        })),
        Answer::Rename => {
            for index in 2.. {
                let mut name = source.file_stem().unwrap_or(name).to_os_string();
                name.push(format!(" ({index})"));
                if let Some(ext) = source.extension() {
                    name.push(".");
                    name.push(ext);
                }
                let path = folder.join(name);
                if optional_metadata(&path)?.is_none() {
                    return Ok(Some(Target {
                        path,
                        replace: false,
                    }));
                }
            }
            unreachable!()
        }
        Answer::Skip => Ok(None),
        _ => Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled")),
    }
}

struct Stage(PathBuf);

impl Stage {
    fn new(folder: &Path) -> io::Result<Self> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        loop {
            let serial = SERIAL.fetch_add(1, Relaxed);
            let path = folder.join(format!(".kou-{}-{time:x}-{serial:x}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        fn cleanup(path: &Path) {
            if let Ok(meta) = fs::symlink_metadata(path) {
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return;
                }
                if meta.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 {
                    unsafe {
                        SetFileAttributesW(wide(path).as_ptr(), FILE_ATTRIBUTE_NORMAL);
                    }
                }
                if meta.is_dir() {
                    if let Ok(entries) = fs::read_dir(path) {
                        for entry in entries.flatten() {
                            cleanup(&entry.path());
                        }
                    }
                    let _ = fs::remove_dir(path);
                } else {
                    let _ = fs::remove_file(path);
                }
            }
        }
        if fs::remove_dir(&self.0).is_err() {
            cleanup(&self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Stamp {
    volume: u64,
    id: [u8; 16],
    change: i64,
    write: i64,
}

fn stamp(file: &File) -> io::Result<Stamp> {
    let mut id = FILE_ID_INFO::default();
    let mut info = FILE_BASIC_INFO::default();
    let handle = file.as_raw_handle();
    unsafe {
        if GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        ) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(Stamp {
        volume: id.VolumeSerialNumber,
        id: id.FileId.Identifier,
        change: info.ChangeTime,
        write: info.LastWriteTime,
    })
}

fn open(source: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(source)
}

struct Entry {
    relative: PathBuf,
    meta: Metadata,
    copied: Mutex<Option<Stamp>>,
}

fn plan(source: &Path, ctl: &Control) -> io::Result<(Vec<Entry>, Vec<Entry>)> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        ctl.check()?;
        let path = child(source, &relative);
        let meta = fs::symlink_metadata(&path)?;
        require_regular(&meta)?;
        ctl.finish_phase_entry();
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                ctl.check()?;
                pending.push(relative.join(entry?.file_name()));
            }
            dirs.push(Entry {
                relative,
                meta,
                copied: Mutex::new(None),
            });
        } else {
            files.push(Entry {
                relative,
                meta,
                copied: Mutex::new(None),
            });
        }
    }
    Ok((dirs, files))
}

fn child(root: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    }
}

fn copy_entry(
    entry: &Entry,
    roots: (&Path, &Path),
    options: Options,
    moving: bool,
    ctl: &Control,
) -> io::Result<()> {
    ctl.check()?;
    let source = child(roots.0, &entry.relative);
    let dest = child(roots.1, &entry.relative);
    let guard = open(&source, FILE_READ_ATTRIBUTES, FILE_SHARE_READ)?;
    let meta = guard.metadata()?;
    require_regular(&meta)?;
    if meta.is_dir() != entry.meta.is_dir() || meta.len() != entry.meta.len() {
        return Err(io::Error::other("Source changed during enumeration"));
    }
    let version = if moving { Some(stamp(&guard)?) } else { None };
    let length = if meta.is_dir() { 0 } else { meta.len() };
    copy(&source, &dest, length, options, ctl).map_err(|error| {
        ctl.check()
            .err()
            .unwrap_or_else(|| io::Error::other(format!("{}: {error}", source.display())))
    })?;
    *entry.copied.lock().unwrap() = version;
    Ok(())
}

fn restore_directory(source: &Path, stage: &Path, entry: &Entry) -> io::Result<()> {
    let source = child(source, &entry.relative);
    let dest = child(stage, &entry.relative);
    let input = open(&source, FILE_READ_ATTRIBUTES, FILE_SHARE_READ)?;
    let output = open(&dest, FILE_WRITE_ATTRIBUTES, FILE_SHARE_READ)?;
    let mut info = FILE_BASIC_INFO::default();
    unsafe {
        if GetFileInformationByHandleEx(
            input.as_raw_handle(),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        info.ChangeTime = 0;
        if SetFileInformationByHandle(
            output.as_raw_handle(),
            FileBasicInfo,
            (&raw const info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn erase(source: &Path, entry: &Entry) -> io::Result<()> {
    const DELETE_ACCESS: u32 = 0x0001_0000;
    let path = child(source, &entry.relative);
    let file = open(&path, DELETE_ACCESS | FILE_READ_ATTRIBUTES, FILE_SHARE_READ)?;
    require_regular(&file.metadata()?)?;
    let mut expected = entry
        .copied
        .lock()
        .unwrap()
        .ok_or_else(|| io::Error::other("Source identity unavailable"))?;
    let current = stamp(&file)?;
    if entry.meta.is_dir() {
        // Removing its children changes a directory's timestamps.
        expected.change = current.change;
        expected.write = current.write;
    }
    if current != expected {
        return Err(io::Error::other(format!(
            "Source changed; retained {}",
            path.display()
        )));
    }
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn transfer_one(
    source: &Path,
    folder: &Path,
    mode: Mode,
    options: Options,
    ctl: &Control,
    ask: &Ask<'_>,
) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        let canonical = fs::canonicalize(source)?;
        if folder
            .ancestors()
            .any(|parent| same_path(parent, &canonical))
        {
            return Err(io::Error::other("Destination is inside the source"));
        }
    }
    let Some(mut dest) = target(source, folder, &meta, ask)? else {
        ctl.skipped.store(true, Relaxed);
        return Ok(());
    };
    let moving = mode == Mode::Move;
    if moving {
        ctl.check()?;
        match rename(source, &dest.path, dest.replace) {
            Ok(()) => return Ok(()),
            Err(error) if error.raw_os_error() == Some(17) => (),
            Err(error) => return Err(error),
        }
    }

    ctl.begin_phase(TransferPhase::Enumerating, 0);
    let (dirs, files) = plan(source, ctl)?;
    let total: u64 = files.iter().map(|entry| entry.meta.len()).sum();
    ctl.total.store(total, Relaxed);
    ctl.files_total.store(files.len(), Relaxed);
    ctl.begin_phase(TransferPhase::CreatingFolders, dirs.len());
    let stage = Stage::new(folder)?;
    let payload = stage.0.join("payload");
    for entry in &dirs {
        copy_entry(
            entry,
            (source, &payload),
            Options {
                flags: COPY_FILE_DIRECTORY,
                ..Options::default()
            },
            moving,
            ctl,
        )?;
        ctl.finish_phase_entry();
    }
    ctl.begin_phase(TransferPhase::Copying, files.len());
    let requested = if options.workers == 0 {
        let (small, small_bytes) = files
            .iter()
            .map(|entry| entry.meta.len())
            .filter(|&length| length <= 1024 * 1024)
            .fold((0, 0), |(count, bytes), length| (count + 1, bytes + length));
        let many_small = small >= 1024 && small_bytes >= total - small_bytes;
        let same_volume = || {
            volume_root(source)
                .zip(volume_root(folder))
                .is_some_and(|(left, right)| left == right)
        };
        if small >= 128 && (small == files.len() || many_small || same_volume()) {
            4
        } else {
            1
        }
    } else {
        options.workers
    };
    let workers = requested.min(files.len()).clamp(1, 16);
    let next = AtomicUsize::new(0);
    let failure = Mutex::new(None);
    let work = || {
        while failure.lock().unwrap().is_none() {
            let Some(entry) = files.get(next.fetch_add(1, Relaxed)) else {
                break;
            };
            let mut entry_options = options;
            if entry.meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
                entry_options.flags =
                    (options.flags & !COPY_FILE_NO_BUFFERING) | COPY_FILE_ENABLE_SPARSE_COPY;
            }
            if let Err(error) = copy_entry(entry, (source, &payload), entry_options, moving, ctl) {
                let mut failure = failure.lock().unwrap();
                if failure.is_none() {
                    *failure = Some(error);
                }
                break;
            }
            ctl.files_done.fetch_add(1, Relaxed);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            scope.spawn(work);
        }
        work();
    });
    if let Some(error) = failure.into_inner().unwrap() {
        return Err(error);
    }
    ctl.begin_phase(TransferPhase::Finalizing, dirs.len());
    for entry in dirs.iter().rev() {
        ctl.check()?;
        restore_directory(source, &payload, entry)?;
        ctl.finish_phase_entry();
    }
    loop {
        ctl.check()?;
        match rename(&payload, &dest.path, dest.replace) {
            Ok(()) => break,
            Err(error) if matches!(error.raw_os_error(), Some(80 | 183)) => {
                let Some(updated) = target(source, folder, &meta, ask)? else {
                    ctl.skipped.store(true, Relaxed);
                    return Ok(());
                };
                dest = updated;
            }
            Err(error) => return Err(error),
        }
    }
    if moving {
        ctl.begin_phase(TransferPhase::RemovingSource, files.len() + dirs.len());
        for entry in files.iter().chain(dirs.iter().rev()) {
            loop {
                ctl.check()?;
                match erase(source, entry) {
                    Ok(()) => {
                        ctl.finish_phase_entry();
                        break;
                    }
                    Err(error) => {
                        let error = io::Error::other(format!(
                            "Destination committed. Source retained at {}: {error}",
                            child(source, &entry.relative).display()
                        ));
                        if !matches!(ask(Issue::Error(&error)), Answer::Retry) {
                            return Err(error);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn transfer(
    source: &Path,
    folder: &Path,
    mode: Mode,
    options: Options,
    ctl: &Control,
    ask: &Ask<'_>,
) -> io::Result<()> {
    transfer_many(
        std::slice::from_ref(&source),
        folder,
        mode,
        options,
        ctl,
        ask,
    )
}

pub fn transfer_many(
    sources: &[impl AsRef<Path>],
    folder: &Path,
    mode: Mode,
    options: Options,
    ctl: &Control,
    ask: &Ask<'_>,
) -> io::Result<()> {
    if sources.is_empty() {
        return Err(io::Error::other("転送する項目がありません。"));
    }
    let folder = fs::canonicalize(folder)?;
    if !folder.is_dir() {
        return Err(io::Error::other("転送先はフォルダーを指定してください。"));
    }
    let sources = sources
        .iter()
        .map(|source| {
            let source = source.as_ref();
            ctl.check()?;
            let parent = source
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let name = source.file_name().ok_or_else(|| {
                io::Error::other("転送するファイルまたはフォルダーを指定してください。")
            })?;
            Ok(fs::canonicalize(parent)?.join(name))
        })
        .collect::<io::Result<Vec<_>>>()?;

    if sources.len() > 1 {
        let mut unique = std::collections::HashSet::new();
        for source in &sources {
            ctl.check()?;
            fs::symlink_metadata(source)?;
            if !unique.insert(source.as_os_str().to_string_lossy().to_uppercase()) {
                return Err(io::Error::other("同じ項目が複数回指定されています。"));
            }
        }
        let in_destination = sources
            .iter()
            .filter(|source| {
                source
                    .parent()
                    .is_some_and(|parent| same_path(parent, &folder))
            })
            .count();
        if in_destination > 0 && in_destination < sources.len() {
            return Err(io::Error::other("転送元の一部が既に転送先にあります。"));
        }
        for source in &sources {
            ctl.check()?;
            if source
                .ancestors()
                .skip(1)
                .any(|parent| unique.contains(&parent.as_os_str().to_string_lossy().to_uppercase()))
            {
                return Err(io::Error::other(
                    "同じフォルダーとその中の項目が同時に指定されています。",
                ));
            }
            if fs::symlink_metadata(source)?.is_dir() {
                let canonical = fs::canonicalize(source)?;
                if folder
                    .ancestors()
                    .any(|parent| same_path(parent, &canonical))
                {
                    return Err(io::Error::other("Destination is inside the source"));
                }
            }
        }
    }

    ctl.items_processed.store(0, Relaxed);
    ctl.items_skipped.store(0, Relaxed);
    for source in &sources {
        transfer_prepared(source, &folder, mode, options, ctl, ask)?;
        if ctl.skipped.load(Relaxed) {
            ctl.items_skipped.fetch_add(1, Relaxed);
        }
        ctl.items_processed.fetch_add(1, Relaxed);
    }
    Ok(())
}

fn transfer_prepared(
    source: &Path,
    folder: &Path,
    mode: Mode,
    options: Options,
    ctl: &Control,
    ask: &Ask<'_>,
) -> io::Result<()> {
    loop {
        ctl.check()?;
        ctl.done.store(0, Relaxed);
        ctl.total.store(0, Relaxed);
        ctl.files_done.store(0, Relaxed);
        ctl.files_total.store(0, Relaxed);
        ctl.skipped.store(false, Relaxed);
        ctl.begin_phase(TransferPhase::Inspecting, 0);
        match transfer_one(source, folder, mode, options, ctl, ask) {
            Err(error)
                if error.kind() != io::ErrorKind::Interrupted
                    && !error.to_string().starts_with("Destination committed.") =>
            {
                if matches!(ask(Issue::Error(&error)), Answer::Retry) {
                    continue;
                }
                return Err(error);
            }
            result => return result,
        }
    }
}
