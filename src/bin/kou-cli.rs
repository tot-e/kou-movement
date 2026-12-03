use kou_movement::{Answer, Control, Issue, Mode, Options, transfer, transfer_many};
use std::{env, io, path::PathBuf};

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let verb = args.next();
    let verb = verb.as_deref().and_then(|s| s.to_str());
    if let Some("copy-many" | "move-many") = verb {
        let mode = if verb == Some("copy-many") {
            Mode::Copy
        } else {
            Mode::Move
        };
        let dest = PathBuf::from(
            args.next()
                .ok_or_else(|| io::Error::other("Missing destination"))?,
        );
        let sources: Vec<_> = args.map(PathBuf::from).collect();
        return transfer_many(
            &sources,
            &dest,
            mode,
            Options::default(),
            &Control::default(),
            &|issue| {
                if let Issue::Conflict(path, _) = issue {
                    eprintln!("Conflict: {}", path.display());
                }
                Answer::Cancel
            },
        );
    }
    let mode = match verb {
        Some("copy" | "shell-copy") => Mode::Copy,
        Some("move" | "shell-move") => Mode::Move,
        _ => {
            return Err(io::Error::other(
                "Usage: kou-cli copy|move SOURCE DEST_DIR [--direct] [--no-offload] [--no-preallocation] [--workers=N] [--io-size=KiB] [--rename|--overwrite|--skip]\n       kou-cli copy-many|move-many DEST_DIR SOURCE...",
            ));
        }
    };
    let source = PathBuf::from(
        args.next()
            .ok_or_else(|| io::Error::other("Missing source"))?,
    );
    let dest = PathBuf::from(
        args.next()
            .ok_or_else(|| io::Error::other("Missing destination"))?,
    );
    if matches!(verb, Some("shell-copy" | "shell-move")) {
        return shell_transfer(&source, &dest, mode);
    }
    let mut options = Options::default();
    let mut conflict = Answer::Cancel;
    use windows_sys::Win32::Storage::FileSystem::*;
    for arg in args {
        match arg.to_str() {
            Some("--direct") => options.flags |= COPY_FILE_NO_BUFFERING,
            Some("--no-offload") => options.flags |= COPY_FILE_NO_OFFLOAD,
            Some("--no-preallocation") => options.flags |= COPY_FILE_DISABLE_PRE_ALLOCATION,
            Some("--rename") => conflict = Answer::Rename,
            Some("--overwrite") => conflict = Answer::Overwrite,
            Some("--skip") => conflict = Answer::Skip,
            Some(s) if s.starts_with("--workers=") => {
                options.workers = s[10..]
                    .parse()
                    .ok()
                    .filter(|n| (1..=16).contains(n))
                    .ok_or_else(|| io::Error::other("Workers must be 1–16"))?;
            }
            Some(s) if s.starts_with("--io-size=") => {
                options.io_size = s[10..]
                    .parse::<u32>()
                    .ok()
                    .filter(|kib| (4..=65536).contains(kib))
                    .map(|kib| kib * 1024)
                    .ok_or_else(|| io::Error::other("I/O size must be 4–65536 KiB"))?;
            }
            _ => return Err(io::Error::other(format!("Unknown option: {arg:?}"))),
        }
    }
    transfer(
        &source,
        &dest,
        mode,
        options,
        &Control::default(),
        &|issue| match issue {
            Issue::Conflict(path, _) => {
                eprintln!("Conflict: {}", path.display());
                conflict
            }
            Issue::Error(_) => Answer::Cancel,
        },
    )
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn shell_transfer(source: &std::path::Path, dest: &std::path::Path, mode: Mode) -> io::Result<()> {
    use windows_sys::Win32::{System::Com::*, UI::Shell::*};
    let mut source = kou_movement::wide(source);
    let mut dest = kou_movement::wide(dest);
    source.push(0);
    dest.push(0);
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: if mode == Mode::Move { FO_MOVE } else { FO_COPY },
        pFrom: source.as_ptr(),
        pTo: dest.as_ptr(),
        fFlags: (FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOCONFIRMMKDIR | FOF_NOERRORUI) as u16,
        ..Default::default()
    };
    unsafe {
        let initialized = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0;
        let result = SHFileOperationW(&mut operation);
        if initialized {
            CoUninitialize();
        }
        if result != 0 || operation.fAnyOperationsAborted != 0 {
            return Err(io::Error::other(format!("SHFileOperationW: {result:#x}")));
        }
    }
    Ok(())
}
