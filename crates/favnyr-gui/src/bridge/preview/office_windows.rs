//! Host the registered out-of-process Shell preview handler in the pane.
use crate::{NativePreview, winutil::ComApartment};
use slint::{
    ComponentHandle, Global, Timer, TimerMode,
    winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, SyncSender, TrySendError},
};
use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos, TranslateMessage, WS_CHILD, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS,
};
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
    pane: HWND,
    rect: RECT,
    _apartment: ComApartment,
}

impl Drop for Host {
    fn drop(&mut self) {
        unsafe {
            let _ = self.handler.Unload();
            let _ = DestroyWindow(self.pane);
        }
    }
}

fn local_rect(rect: RECT) -> RECT {
    RECT {
        right: rect.right - rect.left,
        bottom: rect.bottom - rect.top,
        ..Default::default()
    }
}

impl Host {
    fn place(&mut self, rect: RECT) -> Result<()> {
        let local = local_rect(rect);
        unsafe {
            SetWindowPos(
                self.pane,
                None,
                rect.left,
                rect.top,
                local.right,
                local.bottom,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            )?;
            if local != local_rect(self.rect) {
                self.handler.SetRect(&local)?;
            }
        }
        self.rect = rect;
        Ok(())
    }

    fn open(
        hwnd: HWND,
        path: &str,
        rect: RECT,
        apartment: ComApartment,
        alive: &AtomicBool,
    ) -> Result<Self> {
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
            // Word fills its parent even when SetWindow supplies a smaller rectangle.
            let local = local_rect(rect);
            let pane = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                rect.left,
                rect.top,
                local.right,
                local.bottom,
                Some(hwnd),
                None,
                None,
                None,
            )?;
            let mut host = Self {
                handler,
                pane,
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
            if !alive.load(Ordering::Acquire) {
                return Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_ABORT,
                ));
            }
            host.handler.SetWindow(pane, &local)?;
            host.handler.DoPreview()?;
            if alive.load(Ordering::Acquire) {
                host.place(rect)?;
            }
            Ok(host)
        }
    }
}

// Keep COM creation, resizing and Unload on one message-pumping STA.
// The UI only publishes bounds and never waits for an Office process.
struct Worker {
    bounds: SyncSender<RECT>,
    ready: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

impl Worker {
    fn start(hwnd: HWND, path: String, rect: RECT) -> Option<Self> {
        let hwnd = hwnd.0 as isize;
        let (bounds, updates) = mpsc::sync_channel::<RECT>(1);
        let ready = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let worker = Self {
            bounds,
            ready: ready.clone(),
            alive: alive.clone(),
        };
        std::thread::Builder::new()
            .name("favnyr-office-preview".into())
            .spawn(move || {
                let Some(apartment) = ComApartment::sta() else {
                    return;
                };
                let mut host = match Host::open(HWND(hwnd as _), &path, rect, apartment, &alive) {
                    Ok(host) => host,
                    Err(error) => {
                        tracing::debug!(%error, "Office preview unavailable");
                        return;
                    }
                };
                ready.store(true, Ordering::Release);
                while alive.load(Ordering::Acquire) {
                    unsafe {
                        let mut msg = MSG::default();
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    match updates.recv_timeout(Duration::from_millis(20)) {
                        Ok(rect) if rect != host.rect => {
                            if host.place(rect).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        _ => {}
                    }
                }
            })
            .ok()?;
        Some(worker)
    }

    fn show(&self, rect: RECT) -> i32 {
        match self.bounds.try_send(rect) {
            Err(TrySendError::Disconnected(_)) => -1,
            _ => i32::from(self.ready.load(Ordering::Acquire)),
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
                return 0;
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
                let host = hwnd.and_then(|hwnd| Worker::start(hwnd, path.to_string(), rect));
                (host, timer)
            });
            expiry.restart();
            host.as_ref().map_or(-1, |host| host.show(rect))
        });
}
