use super::*;
use crate::FloatingPreviewWindow;
use slint::winit_030::{
    WinitWindowAccessor,
    winit::{
        event_loop::EventLoop,
        platform::windows::EventLoopBuilderExtWindows,
        raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::MapWindowPoints,
    UI::WindowsAndMessaging::{
        CWP_SKIPINVISIBLE, ChildWindowFromPointEx, GetWindowThreadProcessId, IsZoomed,
    },
};

fn office_at(mut window: HWND, x: i32, y: i32) -> bool {
    let mut point = POINT { x, y };
    unsafe {
        loop {
            let child = ChildWindowFromPointEx(window, point, CWP_SKIPINVISIBLE);
            if child.is_invalid() || child == window {
                return false;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(child, Some(&mut pid));
            if pid != std::process::id() {
                return true;
            }
            MapWindowPoints(Some(window), Some(child), std::slice::from_mut(&mut point));
            window = child;
        }
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop with Word and Excel preview handlers"]
fn office_previews_stay_below_toolbar() {
    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new()
        .with_winit_event_loop_builder(builder)
        .select()
        .unwrap();
    let ui = FloatingPreviewWindow::new().unwrap();
    office::install(&ui);
    ui.show().unwrap();
    let timer = slint::Timer::default();
    let mut files = ["preview.docx", "preview.xlsx"].into_iter().enumerate();
    #[derive(Debug)]
    enum Phase {
        Cleared,
        Opening,
        Resizing,
    }
    let mut phase = Phase::Cleared;
    let small = slint::PhysicalSize::new(640, 480);
    let large = slint::PhysicalSize::new(800, 600);
    let mut since = Instant::now();
    let window = ui.clone_strong();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            let hwnd = window
                .window()
                .with_winit_window(|window| {
                    let RawWindowHandle::Win32(handle) = window.window_handle().unwrap().as_raw()
                    else {
                        unreachable!()
                    };
                    HWND(handle.hwnd.get() as _)
                })
                .expect("native preview window");
            let size = window.window().size();
            let width = size.width as i32;
            let height = size.height as i32;
            let center = office_at(hwnd, width / 2, height / 2);
            let toolbar = office_at(hwnd, width / 2, 12);
            let corner = office_at(hwnd, width - 10, height - 10);
            assert!(!unsafe { IsZoomed(hwnd) }.as_bool());
            assert!(!toolbar, "Office covered the toolbar");
            assert!(
                since.elapsed() < Duration::from_secs(15),
                "timeout in {phase:?} at {size:?}, center={center}, corner={corner}"
            );
            match phase {
                Phase::Cleared if !center && !corner => {
                    let Some((index, name)) = files.next() else {
                        slint::quit_event_loop().unwrap();
                        return;
                    };
                    eprintln!("Opening {name}");
                    window.window().set_size(small);
                    let job = Job {
                        tab: TabId::new(),
                        file: Path::new(env!("CARGO_MANIFEST_DIR"))
                            .join("tests/fixtures")
                            .join(name),
                        serial: index as u64 + 1,
                        page: 0,
                        refresh: false,
                    };
                    let delivery = read(job, size, &pdf::Cache::default(), |_| {});
                    window.set_preview(shown_from(&delivery, Lang::default()).view);
                    phase = Phase::Opening;
                }
                Phase::Opening if center && corner && size == small => {
                    window.window().set_size(large);
                    phase = Phase::Resizing;
                }
                Phase::Resizing if center && corner && size == large => {
                    window.set_preview(Default::default());
                    phase = Phase::Cleared;
                }
                _ => return,
            }
            since = Instant::now();
        },
    );
    slint::run_event_loop_until_quit().unwrap();
    ui.hide().unwrap();
}
