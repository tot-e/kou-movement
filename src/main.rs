#![windows_subsystem = "windows"]

mod explorer;
use kou_movement::{Answer, Control, Issue, Mode, Options, TransferPhase, transfer_many, wide};
use std::{
    env,
    mem::zeroed,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        Gdi::*,
    },
    System::{Com::*, LibraryLoader::GetModuleHandleW},
    UI::{
        Controls::*,
        Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus, VK_ESCAPE, VK_RETURN},
        WindowsAndMessaging::*,
    },
};

const WIDTH: i32 = 560;
const HEIGHT: i32 = 264;
const CONFLICT_HEIGHT: i32 = 368;
const RENAME: usize = 102;
const SKIP: usize = 103;
const OVERWRITE: usize = 104;
const APP_ICON: usize = 1;
const PAUSE: usize = 100;
const CANCEL: usize = 101;
const ASK: u32 = WM_APP + 1;
const FINISHED: u32 = WM_APP + 2;
const BG: u32 = 0x202020;
const PANEL: u32 = 0x303030;
const LINE: u32 = 0x626262;
const TEXT: u32 = 0xe6e6e6;
const MUTED: u32 = 0xbcbcbc;
const ACCENT: u32 = 0xc2c49b;
const FONT: &[u8] = include_bytes!("../assets/x8y12pxDenkiChip.ttf");

struct View {
    control: Arc<Control>,
    sources: Arc<[PathBuf]>,
    dest: String,
    verb: &'static str,
    status: String,
    detail: String,
    font: HFONT,
    title: HFONT,
    pause: HWND,
    cancel: HWND,
    conflict_buttons: [HWND; 3],
    conflict: Option<Conflict>,
    running: bool,
    auto_close: bool,
    failed: bool,
    paused: bool,
    cancelling: bool,
    last_bytes: u64,
    last_tick: Instant,
    started: Instant,
    rate: f64,
}

#[derive(Clone)]
struct Conflict {
    destination: String,
    can_replace: bool,
    reply: mpsc::Sender<Answer>,
}

enum Question {
    Conflict(Conflict),
    Error(String),
}

unsafe fn dialog(hwnd: HWND, text: &str, flags: u32) -> i32 {
    unsafe {
        MessageBoxW(
            hwnd,
            wide(text).as_ptr(),
            wide("kou movement").as_ptr(),
            flags,
        )
    }
}

fn conflict_layout(hwnd: HWND, view: *mut View, visible: bool, can_replace: bool) {
    unsafe {
        let [rename, skip, overwrite] = (*view).conflict_buttons;
        let pause = (*view).pause;
        let cancel = (*view).cancel;
        let cancelling = (*view).cancelling;
        if !visible {
            SetFocus(cancel);
        }
        ShowWindow(rename, if visible { SW_SHOW } else { SW_HIDE });
        ShowWindow(skip, if visible { SW_SHOW } else { SW_HIDE });
        ShowWindow(
            overwrite,
            if visible && can_replace {
                SW_SHOW
            } else {
                SW_HIDE
            },
        );
        EnableWindow(pause, i32::from(!visible && !cancelling));
        let footer_y = if visible { 321 } else { 215 };
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(pause, null_mut(), 288, footer_y, 0, 0, flags);
        SetWindowPos(cancel, null_mut(), 418, footer_y, 0, 0, flags);

        let height = if visible { CONFLICT_HEIGHT } else { HEIGHT };
        let mut rect = bounds(0, 0, WIDTH, height);
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        AdjustWindowRectEx(&mut rect, style, 0, ex_style);
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if visible {
            keep_conflict_on_screen(hwnd);
            SetFocus(rename);
        }
        InvalidateRect(hwnd, null(), 0);
    }
}

fn keep_conflict_on_screen(hwnd: HWND) {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..zeroed()
        };
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect) != 0
            && GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) != 0
            && rect.bottom > info.rcWork.bottom
        {
            let top = (info.rcWork.bottom - (rect.bottom - rect.top)).max(info.rcWork.top);
            SetWindowPos(
                hwnd,
                null_mut(),
                rect.left,
                top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

fn initial_picker_folder(source: &std::path::Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    use windows::{
        Win32::{Storage::FileSystem::GetDriveTypeW, System::WindowsProgramming::DRIVE_FIXED},
        core::PCWSTR,
    };

    let parent = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    if let Ok(absolute) = std::path::absolute(parent)
        && let Some(Component::Prefix(prefix)) = absolute.components().next()
        && let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind()
    {
        let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_FIXED {
            return Some(absolute);
        }
    }
    // Avoid restoring a disconnected network location or removable drive.
    env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

fn pick_folder(source: &std::path::Path) -> windows::core::Result<Option<PathBuf>> {
    use std::os::windows::ffi::OsStringExt;
    use windows::{
        Win32::{
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            UI::Shell::{
                FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
                FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
                SIGDN_FILESYSPATH,
            },
        },
        core::{GUID, HRESULT, PCWSTR, w},
    };

    const CLIENT: GUID = GUID::from_u128(0xd8a91a44_f627_4e14_bd46_4bee7b7b803a);
    const CANCELLED: HRESULT = HRESULT(0x800704C7_u32 as i32);
    unsafe {
        let picker: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        picker.SetClientGuid(&CLIENT)?;
        picker.SetOptions(
            picker.GetOptions()?
                | FOS_PICKFOLDERS
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_NOCHANGEDIR,
        )?;
        picker.SetTitle(w!("転送先フォルダーを選択"))?;
        picker.SetOkButtonLabel(w!("このフォルダーを選択"))?;
        if let Some(absolute) = initial_picker_folder(source) {
            let path = wide(absolute);
            if let Ok(folder) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(path.as_ptr()), None)
            {
                let _ = picker.SetFolder(&folder);
            }
        }
        match picker.Show(None) {
            Err(error) if error.code() == CANCELLED => return Ok(None),
            result => result?,
        }
        let value = picker.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = std::ffi::OsString::from_wide(value.as_wide());
        CoTaskMemFree(value.0.cast());
        Ok(Some(PathBuf::from(path)))
    }
}

unsafe fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &rect, brush);
        DeleteObject(brush);
    }
}

unsafe fn text(dc: HDC, font: HFONT, content: &str, mut rect: RECT, color: u32, align: u32) {
    unsafe {
        SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, color);
        let value = wide(content);
        DrawTextW(
            dc,
            value.as_ptr(),
            value.len() as i32 - 1,
            &mut rect,
            align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    }
}

fn bounds(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

unsafe fn paint(hwnd: HWND, view: &View) {
    unsafe {
        let mut ps: PAINTSTRUCT = zeroed();
        let dc = BeginPaint(hwnd, &mut ps);
        let buffer = CreateCompatibleDC(dc);
        let height = if view.conflict.is_some() {
            CONFLICT_HEIGHT
        } else {
            HEIGHT
        };
        let bitmap = CreateCompatibleBitmap(dc, WIDTH, height);
        if buffer.is_null() || bitmap.is_null() {
            if !buffer.is_null() {
                DeleteDC(buffer);
            }
            if !bitmap.is_null() {
                DeleteObject(bitmap);
            }
            EndPaint(hwnd, &ps);
            return;
        }
        let previous = SelectObject(buffer, bitmap);
        fill(buffer, bounds(0, 0, WIDTH, height), BG);
        text(
            buffer,
            view.title,
            "kou movement",
            bounds(24, 18, 390, 51),
            TEXT,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        text(
            buffer,
            view.font,
            view.verb,
            bounds(390, 18, 536, 51),
            ACCENT,
            DT_RIGHT,
        );
        fill(buffer, bounds(24, 60, 536, 61), LINE);
        let items = view.sources.len();
        let processed = view.control.items_processed.load(Relaxed).min(items);
        let current = processed.min(items - 1);
        let source_label = if items == 1 {
            format!("元  {}", view.sources[current].display())
        } else {
            format!(
                "元  {}/{}  {}",
                current + 1,
                items,
                view.sources[current].display()
            )
        };
        text(
            buffer,
            view.font,
            &source_label,
            bounds(24, 72, 536, 94),
            MUTED,
            DT_LEFT | DT_PATH_ELLIPSIS,
        );
        text(
            buffer,
            view.font,
            &format!("先  {}", view.dest),
            bounds(24, 96, 536, 118),
            MUTED,
            DT_LEFT | DT_PATH_ELLIPSIS,
        );
        let (phase, phase_done, phase_total) = view.control.phase_progress();
        let active = view.running && !view.cancelling && !view.paused && view.conflict.is_none();
        let status = if active {
            match phase {
                TransferPhase::Inspecting => "準備中",
                TransferPhase::Enumerating => "転送する項目を調査中",
                TransferPhase::CreatingFolders => "フォルダーを作成中",
                TransferPhase::Copying => "転送中",
                TransferPhase::Finalizing => "転送先を確定中",
                TransferPhase::RemovingSource => "転送済みの移動元を削除中",
            }
        } else {
            &view.status
        };
        text(
            buffer,
            view.font,
            status,
            bounds(24, 128, 536, 152),
            TEXT,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        let done = view.control.done.load(Relaxed);
        let total = view.control.total.load(Relaxed);
        let files = view.control.files_done.load(Relaxed);
        let file_total = view.control.files_total.load(Relaxed);
        let item_fraction = if view.status == "完了" {
            1.0
        } else if total > 0 {
            (done as f64 / total as f64).min(1.0)
        } else if file_total > 0 {
            files as f64 / file_total as f64
        } else {
            0.0
        };
        let fraction = if items == 1 || processed == items {
            if processed == items {
                1.0
            } else {
                item_fraction
            }
        } else {
            (processed as f64 + item_fraction) / items as f64
        };
        fill(buffer, bounds(24, 158, 536, 170), LINE);
        fill(buffer, bounds(25, 159, 535, 169), PANEL);
        fill(
            buffer,
            bounds(25, 159, 25 + (510.0 * fraction) as i32, 169),
            ACCENT,
        );
        let details = if !view.detail.is_empty() {
            view.detail.clone()
        } else if view.running && phase == TransferPhase::Enumerating {
            format!("{phase_done} 項目を確認")
        } else if view.running && phase_total > 0 && phase != TransferPhase::Copying {
            format!("{phase_done}/{phase_total} 項目")
        } else {
            let eta = if view.rate > 0.0 && !view.paused && view.running {
                format!("{:.0} 秒", total.saturating_sub(done) as f64 / view.rate)
            } else {
                "—".to_owned()
            };
            format!(
                "{files}/{file_total} 件    {:.1} MiB/s    残り {eta}",
                view.rate / 1048576.0
            )
        };
        text(
            buffer,
            view.font,
            &details,
            bounds(24, 177, 536, 201),
            MUTED,
            DT_LEFT | DT_END_ELLIPSIS,
        );
        if let Some(conflict) = &view.conflict {
            fill(buffer, bounds(24, 208, 536, 209), LINE);
            text(
                buffer,
                view.font,
                "転送先に同じ名前の項目があります",
                bounds(24, 215, 536, 238),
                ACCENT,
                DT_LEFT,
            );
            text(
                buffer,
                view.font,
                &conflict.destination,
                bounds(24, 239, 536, 261),
                TEXT,
                DT_LEFT | DT_PATH_ELLIPSIS,
            );
        }
        BitBlt(dc, 0, 0, WIDTH, height, buffer, 0, 0, SRCCOPY);
        SelectObject(buffer, previous);
        DeleteObject(bitmap);
        DeleteDC(buffer);
        EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn window(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut View;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        match msg {
            WM_PAINT => paint(hwnd, &*ptr),
            WM_ERASEBKGND => return 1,
            WM_DRAWITEM => {
                let item = &*(l as *const DRAWITEMSTRUCT);
                let mut rect = item.rcItem;
                fill(
                    item.hDC,
                    rect,
                    if item.itemState & ODS_FOCUS != 0 {
                        ACCENT
                    } else {
                        LINE
                    },
                );
                rect.left += 1;
                rect.top += 1;
                rect.right -= 1;
                rect.bottom -= 1;
                fill(
                    item.hDC,
                    rect,
                    if item.itemState & ODS_SELECTED != 0 {
                        LINE
                    } else {
                        PANEL
                    },
                );
                let view = &*ptr;
                let label = match item.CtlID as usize {
                    PAUSE if view.paused => "再開",
                    PAUSE => "一時停止",
                    RENAME => "別名で保存",
                    SKIP => "スキップ",
                    OVERWRITE => "上書き",
                    _ if !view.running => "閉じる",
                    _ => "キャンセル",
                };
                let color = if item.itemState & ODS_DISABLED != 0 {
                    MUTED
                } else {
                    TEXT
                };
                text(item.hDC, view.font, label, rect, color, DT_CENTER);
                return 1;
            }
            WM_TIMER => {
                let view = &mut *ptr;
                let now = Instant::now();
                let bytes = view.control.done.load(Relaxed);
                let elapsed = view.last_tick.elapsed().as_secs_f64().max(0.001);
                view.rate = if view.paused
                    || view.conflict.is_some()
                    || view.control.phase_progress().0 != TransferPhase::Copying
                    || bytes < view.last_bytes
                {
                    0.0
                } else {
                    view.rate * 0.55 + ((bytes - view.last_bytes) as f64 / elapsed) * 0.45
                };
                view.last_tick = now;
                view.last_bytes = bytes;
                let top = if view.sources.len() > 1 { 68 } else { 123 };
                let area = bounds(20, top, 539, 206);
                InvalidateRect(hwnd, &area, 0);
            }
            WM_COMMAND if matches!(w & 0xffff, RENAME | SKIP | OVERWRITE) => {
                let view = &mut *ptr;
                let answer = match w & 0xffff {
                    RENAME => Some(Answer::Rename),
                    SKIP => Some(Answer::Skip),
                    OVERWRITE if view.conflict.as_ref().is_some_and(|item| item.can_replace) => {
                        Some(Answer::Overwrite)
                    }
                    _ => None,
                };
                if let Some(answer) = answer
                    && let Some(conflict) = view.conflict.take()
                {
                    view.status = if view.paused {
                        "一時停止中"
                    } else {
                        "処理中"
                    }
                    .into();
                    conflict_layout(hwnd, ptr, false, false);
                    let _ = conflict.reply.send(answer);
                }
            }
            WM_COMMAND
                if w & 0xffff == PAUSE
                    && (*ptr).running
                    && !(*ptr).cancelling
                    && (*ptr).conflict.is_none() =>
            {
                let view = &mut *ptr;
                view.paused = view.control.pause();
                view.status = if view.paused {
                    "一時停止中"
                } else {
                    "処理中"
                }
                .into();
                let (button, paused) = (view.pause, view.paused);
                SetWindowTextW(
                    button,
                    wide(if paused { "再開" } else { "一時停止" }).as_ptr(),
                );
                InvalidateRect(button, null(), 0);
                InvalidateRect(hwnd, null(), 0);
            }
            WM_CLOSE | WM_COMMAND if msg == WM_CLOSE || w & 0xffff == CANCEL => {
                if (*ptr).running {
                    let view = &mut *ptr;
                    view.control.cancel();
                    view.cancelling = true;
                    view.status = "キャンセル処理中".into();
                    let pause = view.pause;
                    if let Some(conflict) = view.conflict.take() {
                        conflict_layout(hwnd, ptr, false, false);
                        let _ = conflict.reply.send(Answer::Cancel);
                    }
                    EnableWindow(pause, 0);
                    InvalidateRect(hwnd, null(), 0);
                } else {
                    DestroyWindow(hwnd);
                }
            }
            ASK => {
                if (*ptr).cancelling {
                    return 0;
                }
                let question = &*(l as *const Question);
                return match question {
                    Question::Conflict(conflict) => {
                        if (*ptr).conflict.is_some() {
                            return 0;
                        }
                        (*ptr).conflict = Some(conflict.clone());
                        (*ptr).status = "競合の選択待ち".into();
                        (*ptr).rate = 0.0;
                        conflict_layout(hwnd, ptr, true, conflict.can_replace);
                        1
                    }
                    Question::Error(error) => {
                        if dialog(hwnd, error, MB_RETRYCANCEL | MB_ICONWARNING) == IDRETRY {
                            4
                        } else {
                            0
                        }
                    }
                };
            }
            FINISHED => {
                let result = Box::from_raw(l as *mut std::io::Result<()>);
                let view = &mut *ptr;
                view.running = false;
                view.failed = result.is_err();
                if view.auto_close {
                    DestroyWindow(hwnd);
                    return 0;
                }
                view.rate = 0.0;
                match *result {
                    Ok(()) if view.sources.len() > 1 => {
                        let skipped = view.control.items_skipped.load(Relaxed);
                        view.status = "完了".into();
                        view.detail = format!(
                            "転送 {} 項目    スキップ {skipped} 項目",
                            view.sources.len() - skipped
                        );
                    }
                    Ok(()) if view.control.skipped.load(Relaxed) => {
                        view.status = "スキップ".into();
                        view.detail = "同名の項目をスキップしました。".into();
                    }
                    Ok(()) => {
                        view.status = "完了".into();
                        let bytes = view.control.done.load(Relaxed);
                        let files = view.control.files_done.load(Relaxed);
                        let elapsed = view.started.elapsed().as_secs_f64().max(0.001);
                        view.detail = if bytes == 0 {
                            format!("{elapsed:.2} 秒")
                        } else {
                            format!(
                                "{files} 件    {:.1} MiB/s    {elapsed:.2} 秒",
                                bytes as f64 / elapsed / 1048576.0
                            )
                        };
                    }
                    Err(ref error) => {
                        view.status =
                            if view.cancelling || error.kind() == std::io::ErrorKind::Interrupted {
                                "キャンセル"
                            } else {
                                "エラー"
                            }
                            .into();
                        view.detail = error.to_string();
                    }
                }
                let (pause, cancel) = (view.pause, view.cancel);
                KillTimer(hwnd, 1);
                EnableWindow(pause, 0);
                SetWindowTextW(cancel, wide("閉じる").as_ptr());
                InvalidateRect(cancel, null(), 0);
                InvalidateRect(hwnd, null(), 0);
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, w, l),
        }
        0
    }
}

fn start(
    sources: Arc<[PathBuf]>,
    dest: PathBuf,
    mode: Mode,
    auto_close: bool,
) -> Result<(), &'static str> {
    unsafe {
        let instance = GetModuleHandleW(null());
        let mut count = 0;
        let resource = AddFontMemResourceEx(
            FONT.as_ptr().cast(),
            FONT.len() as u32,
            null(),
            &raw mut count,
        );
        if resource.is_null() {
            return Err("添付フォントを読み込めませんでした。");
        }
        let create_font = |height| {
            CreateFontW(
                height,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                NONANTIALIASED_QUALITY as u32,
                0,
                wide("x8y12pxDenkiChip").as_ptr(),
            )
        };
        let control = Arc::new(Control::default());
        let mut view = Box::new(View {
            control: control.clone(),
            sources: Arc::clone(&sources),
            dest: dest.display().to_string(),
            verb: if mode == Mode::Move {
                "移動"
            } else {
                "コピー"
            },
            status: "準備中".into(),
            detail: String::new(),
            font: create_font(-16),
            title: create_font(-24),
            pause: null_mut(),
            cancel: null_mut(),
            conflict_buttons: [null_mut(); 3],
            conflict: None,
            running: true,
            auto_close,
            failed: false,
            paused: false,
            cancelling: false,
            last_bytes: 0,
            last_tick: Instant::now(),
            started: Instant::now(),
            rate: 0.0,
        });
        let class_name = wide("KouMovementWindow");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class_name.as_ptr(),
            hIcon: LoadIconW(instance, std::ptr::without_provenance(APP_ICON)),
            ..zeroed()
        };
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut size = bounds(0, 0, WIDTH, HEIGHT);
        AdjustWindowRectEx(&mut size, style, 0, WS_EX_CONTROLPARENT);
        let hwnd = if RegisterClassW(&class) == 0 {
            null_mut()
        } else {
            CreateWindowExW(
                WS_EX_CONTROLPARENT,
                class_name.as_ptr(),
                wide("kou movement").as_ptr(),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                size.right - size.left,
                size.bottom - size.top,
                null_mut(),
                null_mut(),
                instance,
                (&raw mut *view).cast(),
            )
        };
        if !hwnd.is_null() {
            let button = |id, x, y, label, visible| {
                CreateWindowExW(
                    0,
                    wide("BUTTON").as_ptr(),
                    wide(label).as_ptr(),
                    WS_CHILD
                        | (if visible { WS_VISIBLE } else { 0 })
                        | WS_TABSTOP
                        | BS_OWNERDRAW as u32,
                    x,
                    y,
                    118,
                    32,
                    hwnd,
                    id as _,
                    instance,
                    null(),
                )
            };
            let dark: i32 = 1;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&raw const dark).cast(),
                size_of::<i32>() as u32,
            );
            let pause = button(PAUSE, 288, 215, "一時停止", true);
            let cancel = button(CANCEL, 418, 215, "キャンセル", true);
            view.conflict_buttons = [
                button(RENAME, 24, 271, "別名で保存", false),
                button(SKIP, 154, 271, "スキップ", false),
                button(OVERWRITE, 418, 271, "上書き", false),
            ];
            view.pause = pause;
            view.cancel = cancel;
            ShowWindow(hwnd, SW_SHOW);
            SetFocus(pause);
            SetTimer(hwnd, 1, 250, None);
            let window_handle = hwnd as usize;
            let worker = std::thread::spawn(move || {
                let hwnd = window_handle as HWND;
                let result = transfer_many(
                    &sources,
                    &dest,
                    mode,
                    Options::default(),
                    &control,
                    &|issue| {
                        if auto_close {
                            return Answer::Cancel;
                        }
                        match issue {
                            Issue::Conflict(path, can_replace) => {
                                let (reply, response) = mpsc::channel();
                                let question = Question::Conflict(Conflict {
                                    destination: path.display().to_string(),
                                    can_replace,
                                    reply,
                                });
                                if SendMessageW(
                                    window_handle as HWND,
                                    ASK,
                                    0,
                                    (&raw const question) as isize,
                                ) == 0
                                {
                                    return Answer::Cancel;
                                }
                                drop(question);
                                response.recv().unwrap_or(Answer::Cancel)
                            }
                            Issue::Error(error) => {
                                let question = Question::Error(error.to_string());
                                if SendMessageW(
                                    window_handle as HWND,
                                    ASK,
                                    0,
                                    (&raw const question) as isize,
                                ) == 4
                                {
                                    Answer::Retry
                                } else {
                                    Answer::Cancel
                                }
                            }
                        }
                    },
                );
                let raw = Box::into_raw(Box::new(result));
                if PostMessageW(hwnd, FINISHED, 0, raw as isize) == 0 {
                    drop(Box::from_raw(raw));
                }
            });
            let mut message: MSG = zeroed();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                if message.message == WM_KEYDOWN && view.conflict.is_some() {
                    if message.wParam == VK_ESCAPE as usize {
                        SendMessageW(hwnd, WM_COMMAND, CANCEL, 0);
                        continue;
                    }
                    if message.wParam == VK_RETURN as usize {
                        let focused = GetDlgCtrlID(GetFocus()) as usize;
                        if matches!(focused, RENAME | SKIP | OVERWRITE | CANCEL) {
                            SendMessageW(hwnd, WM_COMMAND, focused, 0);
                            continue;
                        }
                    }
                }
                if IsDialogMessageW(hwnd, &message) == 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            control_after_loop(&mut view);
            let _ = worker.join();
        }
        DeleteObject(view.font);
        DeleteObject(view.title);
        RemoveFontMemResourceEx(resource);
        if hwnd.is_null() {
            Err("ウィンドウを作成できませんでした。")
        } else if auto_close && view.failed {
            Err("転送が完了しませんでした。")
        } else {
            Ok(())
        }
    }
}

fn control_after_loop(view: &mut View) {
    view.control.cancel();
    if let Some(conflict) = view.conflict.take() {
        let _ = conflict.reply.send(Answer::Cancel);
    }
}

fn main() {
    let mut args = env::args_os().skip(1);
    let verb = args.next();
    let (mode, from_explorer, multiple) = match verb.as_deref().and_then(|value| value.to_str()) {
        Some("copy") => (Mode::Copy, false, false),
        Some("move") => (Mode::Move, false, false),
        Some("copy-many") => (Mode::Copy, false, true),
        Some("move-many") => (Mode::Move, false, true),
        Some("--explorer-copy") => (Mode::Copy, true, true),
        Some("--explorer-move") => (Mode::Move, true, true),
        _ => {
            unsafe {
                dialog(
                    null_mut(),
                    "エクスプローラーで転送する項目を選択し、右クリックの「その他のオプションを表示」から kou movement を選択します。",
                    MB_OK,
                );
            }
            return;
        }
    };
    let initialized = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) } >= 0;
    let result = run_transfer(mode, from_explorer, multiple, args);
    if initialized {
        unsafe {
            CoUninitialize();
        }
    }
    if result {
        std::process::exit(1);
    }
}

fn run_transfer(
    mode: Mode,
    from_explorer: bool,
    multiple: bool,
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> bool {
    let (sources, dest, auto_close): (Vec<PathBuf>, Option<PathBuf>, bool) = if from_explorer {
        let class = if mode == Mode::Copy {
            &explorer::COPY_CLASS
        } else {
            &explorer::MOVE_CLASS
        };
        match explorer::wait_for_selection(class) {
            Ok(paths) => (paths, None, false),
            Err(error) => {
                unsafe {
                    dialog(null_mut(), &error.to_string(), MB_OK | MB_ICONERROR);
                }
                return true;
            }
        }
    } else if multiple {
        let dest = args.next().map(PathBuf::from);
        (args.map(PathBuf::from).collect(), dest, false)
    } else {
        let Some(source) = args.next() else {
            return false;
        };
        (
            vec![source.into()],
            args.next().map(PathBuf::from),
            args.next().is_some_and(|arg| arg == "--auto-close"),
        )
    };

    let Some(first) = sources.first() else {
        unsafe {
            dialog(
                null_mut(),
                "転送する項目がありません。",
                MB_OK | MB_ICONERROR,
            );
        }
        return true;
    };
    let dest = match dest {
        Some(path) => Some(path),
        None => match pick_folder(first) {
            Ok(path) => path,
            Err(error) => {
                unsafe {
                    dialog(
                        null_mut(),
                        &format!("転送先の選択画面を開けませんでした。\n{error}"),
                        MB_OK | MB_ICONERROR,
                    );
                }
                return true;
            }
        },
    };
    if let Some(dest) = dest
        && let Err(error) = start(sources.into(), dest, mode, auto_close)
    {
        if !auto_close {
            unsafe {
                dialog(null_mut(), error, MB_OK | MB_ICONERROR);
            }
        }
        return true;
    }
    false
}
