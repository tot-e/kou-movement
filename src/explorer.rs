use std::{
    cell::RefCell,
    ffi::{OsString, c_void},
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    ptr::{null_mut, write},
    rc::Rc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_NOAGGREGATION, DV_E_FORMATETC, E_FAIL, E_POINTER, HANDLE, POINTL, WAIT_FAILED,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::{
            Com::{
                CLSCTX_LOCAL_SERVER, CoRegisterClassObject, CoRevokeClassObject, DVASPECT_CONTENT,
                FORMATETC, IClassFactory, IClassFactory_Impl, IDataObject, REGCLS_SINGLEUSE,
                TYMED_HGLOBAL,
            },
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget,
                IDropTarget_Impl, ReleaseStgMedium,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
            Threading::{CreateEventW, SetEvent},
        },
        UI::{
            Shell::{DragQueryFileW, HDROP},
            WindowsAndMessaging::{
                DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
                PeekMessageW, QS_ALLINPUT, WM_QUIT,
            },
        },
    },
    core::{BOOL, Error, GUID, IUnknown, Interface, Ref, Result, implement},
};

pub const COPY_CLASS: GUID = GUID::from_u128(0x23f73c8f_80da_4766_aa4f_d55d8fc52946);
pub const MOVE_CLASS: GUID = GUID::from_u128(0x1ef07291_d264_4c43_a8ee_0939ce14a772);
struct Selection {
    ready: OwnedHandle,
    paths: RefCell<Option<Result<Vec<PathBuf>>>>,
}

impl Selection {
    fn new() -> Result<Self> {
        let handle = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Self {
            ready: unsafe { OwnedHandle::from_raw_handle(handle.0) },
            paths: RefCell::new(None),
        })
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.ready.as_raw_handle())
    }

    fn complete(&self, paths: Result<Vec<PathBuf>>) -> Result<()> {
        *self.paths.borrow_mut() = Some(paths);
        unsafe { SetEvent(self.handle()) }
    }

    fn wait(&self, timeout_ms: u32) -> Result<Vec<PathBuf>> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let handles = [self.handle()];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let millis = remaining.as_millis().min(u128::from(u32::MAX - 1)) as u32;
            let waited = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    millis,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if waited == WAIT_OBJECT_0 {
                return self
                    .paths
                    .borrow_mut()
                    .take()
                    .ok_or_else(|| Error::from(E_FAIL))?;
            }
            if waited == WAIT_FAILED {
                return Err(Error::from_thread());
            }
            if waited == WAIT_TIMEOUT || remaining.is_zero() {
                return Err(Error::new(
                    E_FAIL,
                    "エクスプローラーから項目を受信できませんでした。",
                ));
            }
            // PeekMessageW services sent messages, including calls into this STA.
            let mut message = MSG::default();
            unsafe {
                if PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    if message.message == WM_QUIT {
                        return Err(E_FAIL.into());
                    }
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

fn file_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn receive_paths(data: &IDataObject) -> Result<Vec<PathBuf>> {
    unsafe {
        let mut medium = data.GetData(&file_format())?;
        let result = (|| {
            if medium.tymed != TYMED_HGLOBAL.0 as u32 {
                return Err(DV_E_FORMATETC.into());
            }
            let drop = HDROP(medium.u.hGlobal.0);
            let count = DragQueryFileW(drop, u32::MAX, None);
            if count == 0 {
                return Err(DV_E_FORMATETC.into());
            }
            (0..count)
                .map(|index| {
                    let len = DragQueryFileW(drop, index, None) as usize;
                    let mut name = vec![0; len + 1];
                    if len == 0 || DragQueryFileW(drop, index, Some(&mut name)) as usize != len {
                        return Err(Error::from(DV_E_FORMATETC));
                    }
                    Ok(PathBuf::from(OsString::from_wide(&name[..len])))
                })
                .collect()
        })();
        ReleaseStgMedium(&mut medium);
        result
    }
}

#[implement(IDropTarget)]
struct DropTarget {
    selection: Rc<Selection>,
    supported: std::cell::Cell<bool>,
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.supported.set(
            data.as_ref()
                .is_some_and(|object| unsafe { object.QueryGetData(&file_format()).is_ok() }),
        );
        self.DragOver(MODIFIERKEYS_FLAGS(0), &POINTL::default(), effect)
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        if effect.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            write(
                effect,
                if self.supported.get() {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                },
            );
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.supported.set(false);
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        if effect.is_null() {
            return Err(E_POINTER.into());
        }
        let result = data
            .as_ref()
            .ok_or_else(|| Error::from(E_POINTER))
            .and_then(receive_paths);
        // Read the data while the originating Shell apartment is servicing Drop.
        // The transfer engine handles source removal, so Explorer must never receive MOVE.
        unsafe {
            write(
                effect,
                if result.is_ok() {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                },
            );
        }
        let outcome = result.as_ref().map(|_| ()).map_err(Clone::clone);
        self.selection.complete(result)?;
        outcome
    }
}

#[implement(IClassFactory)]
struct Factory(Rc<Selection>);

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        id: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        if object.is_null() || id.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            write(object, null_mut());
        }
        if outer.as_ref().is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let target: IDropTarget = DropTarget {
            selection: Rc::clone(&self.0),
            supported: false.into(),
        }
        .into();
        unsafe { target.query(id, object).ok() }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

pub fn wait_for_selection(class: &GUID) -> Result<Vec<PathBuf>> {
    let selection = Rc::new(Selection::new()?);
    let factory: IClassFactory = Factory(Rc::clone(&selection)).into();
    let registration =
        unsafe { CoRegisterClassObject(class, &factory, CLSCTX_LOCAL_SERVER, REGCLS_SINGLEUSE)? };
    let result = selection.wait(30_000);
    unsafe {
        let _ = CoRevokeClassObject(registration);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

    #[test]
    fn sta_wait_delivers_completed_selection() {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
        let result = (|| {
            let selected = Selection::new()?;
            let path = PathBuf::from("サンプル.txt");
            selected.complete(Ok(vec![path.clone()]))?;
            assert_eq!(selected.wait(1000)?, vec![path]);
            Ok::<(), Error>(())
        })();
        unsafe { CoUninitialize() };
        result.unwrap();
    }
}
