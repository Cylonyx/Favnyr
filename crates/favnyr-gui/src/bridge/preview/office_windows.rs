//! Host the registered out-of-process Shell preview handler in the pane.
use crate::{NativePreview, winutil::ComApartment};
use slint::{
    ComponentHandle, Global, Timer, TimerMode,
    winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration};
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::Com::{
            CLSCTX_LOCAL_SERVER, CLSIDFromString, CoCreateInstance, STGM_READ, STGM_SHARE_DENY_NONE,
        },
        UI::Shell::{
            ASSOCF_NONE, ASSOCSTR_SHELLEXTENSION, AssocQueryStringW, IPreviewHandler,
            PropertiesSystem::{IInitializeWithFile, IInitializeWithStream},
            SHCreateStreamOnFileEx,
        },
    },
    core::{Interface, PCWSTR, PWSTR, Result, w},
};

struct Host {
    handler: IPreviewHandler,
    rect: RECT,
    _apartment: ComApartment,
}

impl Drop for Host {
    fn drop(&mut self) {
        unsafe {
            let _ = self.handler.Unload();
        }
    }
}

impl Host {
    fn open(hwnd: HWND, path: &str, rect: RECT, apartment: ComApartment) -> Result<Self> {
        let mut class = [0u16; 64];
        let mut len = class.len() as u32;
        let extension = if path.to_ascii_lowercase().ends_with(".docx") {
            w!(".docx")
        } else {
            w!(".xlsx")
        };
        let path = crate::winutil::wide(path);
        // The extra association key is the Shell's preview handler category.
        unsafe {
            AssocQueryStringW(
                ASSOCF_NONE,
                ASSOCSTR_SHELLEXTENSION,
                extension,
                w!("{8895b1c6-b41f-4c1c-a562-0d564250836f}"),
                Some(PWSTR(class.as_mut_ptr())),
                &mut len,
            )
            .ok()?;
            let clsid = CLSIDFromString(PCWSTR(class.as_ptr()))?;
            let handler: IPreviewHandler = CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER)?;
            let host = Self {
                handler,
                rect,
                _apartment: apartment,
            };
            let path = PCWSTR(path.as_ptr());
            if let Ok(init) = host.handler.cast::<IInitializeWithStream>() {
                let stream = SHCreateStreamOnFileEx(
                    path,
                    STGM_READ.0 | STGM_SHARE_DENY_NONE.0,
                    0,
                    false,
                    None,
                )?;
                init.Initialize(&stream, STGM_READ.0)?;
            } else {
                host.handler
                    .cast::<IInitializeWithFile>()?
                    .Initialize(path, STGM_READ.0)?;
            }
            host.handler.SetWindow(hwnd, &rect)?;
            host.handler.DoPreview()?;
            Ok(host)
        }
    }
}

pub(super) fn install<C: ComponentHandle + 'static>(window: &C)
where
    for<'a> NativePreview<'a>: Global<'a, C>,
{
    let weak = window.as_weak();
    let hosts = Rc::new(RefCell::new(HashMap::new()));
    window
        .global::<NativePreview>()
        .on_show(move |id, path, left, top, width, height| {
            let rect = RECT {
                left,
                top,
                right: left + width,
                bottom: top + height,
            };
            let weak_hosts = Rc::downgrade(&hosts);
            let Ok(mut map) = hosts.try_borrow_mut() else {
                return true;
            };
            let (host, expiry) = map.entry(id).or_insert_with(|| {
                let timer = Timer::default();
                // A destroyed pane stops reporting its bounds. Release the file
                // even when closing a tab destroys all its Slint elements.
                timer.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(160),
                    move || {
                        if let Some(hosts) = weak_hosts.upgrade() {
                            hosts.borrow_mut().remove(&id);
                        }
                    },
                );
                let hwnd = weak.upgrade().and_then(|window| {
                    window
                        .window()
                        .with_winit_window(|native| match native.window_handle().ok()?.as_raw() {
                            RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as _)),
                            _ => None,
                        })
                        .flatten()
                });
                let host = hwnd.zip(ComApartment::sta()).and_then(|(hwnd, apartment)| {
                    Host::open(hwnd, &path, rect, apartment)
                        .inspect_err(|error| tracing::debug!(%error, "Office preview unavailable"))
                        .ok()
                });
                (host, timer)
            });
            expiry.restart();
            let Some(host) = host else { return false };
            if host.rect != rect {
                if unsafe { host.handler.SetRect(&rect) }.is_err() {
                    return false;
                }
                host.rect = rect;
            }
            true
        });
}
