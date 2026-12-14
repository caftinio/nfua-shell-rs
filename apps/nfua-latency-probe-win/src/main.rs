//! NFUA Latency Probe for Windows: raw-input polling proof, DXGI flip-model frame proof and the
//! shared 1200×630 proof card, in one portable `.exe` that needs only DLLs shipped with Windows.
//!
//! ```text
//! nfua-latency-probe.exe                                   open the window
//! nfua-latency-probe.exe --card-demo OUT.png [--scale S] [--lang en|uk]
//!                        [--validated ID --test-render-badge]
//!                                                          render the demo card and exit
//! nfua-latency-probe.exe --test-api-base http://127.0.0.1:PORT
//!                                                          validate against a local mock
//! ```
//!
//! Sample numbers never carry a validation badge: `--validated` is only drawn together with the
//! explicit `--test-render-badge` of layout tests.

#![cfg_attr(windows, windows_subsystem = "windows")]
// The platform-neutral modules are only called by the Windows window; elsewhere only tests use them.
#![cfg_attr(not(windows), allow(dead_code))]

mod frames;
/// Generates and checks `res/nfua-probe.ico` (the build embeds the file).
#[cfg(test)]
mod icon;
mod input;
mod layout;
mod names;
mod pixels;
mod raw;
mod scene;
mod scroll;
mod strings;
mod url;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod d3d;
#[cfg(windows)]
mod devices;
#[cfg(windows)]
mod export;
#[cfg(windows)]
mod ffi;
#[cfg(windows)]
mod gdi;
#[cfg(windows)]
mod input_thread;
#[cfg(windows)]
mod sysinfo;
#[cfg(windows)]
mod winhttp;

/// `--card-demo` options: output, scale, language, validated id and whether a test render may
/// draw that id on the sample numbers.
#[derive(Debug, PartialEq)]
pub struct DemoArgs {
    pub out: String,
    pub scale: f32,
    pub lang: String,
    pub validated: Option<String>,
    pub test_badge: bool,
}

pub fn parse_demo(args: &[String]) -> Option<Result<DemoArgs, String>> {
    let i = args.iter().position(|a| a == "--card-demo")?;
    let val = |name: &str| args.iter().position(|a| a == name).and_then(|j| args.get(j + 1)).cloned();
    let Some(out) = args.get(i + 1).filter(|v| !v.starts_with("--")).cloned() else {
        return Some(Err("--card-demo needs an output file".into()));
    };
    let scale = match val("--scale").map(|v| v.parse::<f32>()) {
        None => 1.0,
        Some(Ok(s)) if (0.5..=4.0).contains(&s) => s,
        _ => return Some(Err("--scale needs 0.5 … 4".into())),
    };
    let lang = val("--lang").unwrap_or_else(|| "en".into());
    let validated = val("--validated").filter(|v| nfua_probe_core::validate::valid_id(v));
    let test_badge = args.iter().any(|a| a == "--test-render-badge");
    Some(Ok(DemoArgs { out, scale, lang, validated, test_badge }))
}

/// The demo summary of `a`: sample numbers, badge only for an explicit test render.
pub fn demo_summary(a: &DemoArgs) -> nfua_probe_core::summary::ProbeSummary {
    let mut sum = nfua_probe_core::demo::summary(nfua_probe_core::summary::Platform::Windows);
    nfua_probe_core::demo::localize(&mut sum, &a.lang);
    sum.demo = true;
    sum.demo_badge = a.test_badge;
    sum.validated_id = a.validated.clone();
    sum
}

#[cfg(not(windows))]
fn main() {
    eprintln!("nfua-latency-probe-win is the Windows build; on Linux run nfua-latency-probe.");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(demo) = parse_demo(&args) {
        std::process::exit(match demo.and_then(card_demo) {
            Ok(()) => 0,
            Err(_) => 1,
        });
    }
    let base = match nfua_probe_core::validate::api_base_from_args(&args) {
        Ok(b) => b,
        Err(e) => {
            let (text, caption) = (ffi::wide(&e), ffi::wide("NFUA Latency Probe"));
            // SAFETY: valid NUL-terminated strings, no owner window.
            unsafe { ffi::MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), ffi::MB_OK | ffi::MB_ICONERROR) };
            std::process::exit(2);
        }
    };
    run_window(base);
}

#[cfg(windows)]
fn card_demo(a: DemoArgs) -> Result<(), String> {
    let sum = demo_summary(&a);
    let (png, odd) = export::card_png(&sum, a.scale, &a.lang)?;
    std::fs::write(&a.out, png).map_err(|e| e.to_string())?;
    if odd > 0 {
        return Err(format!("{odd} pixels outside the card palette"));
    }
    Ok(())
}

/// The application icon at `cx × cy` from the `.exe` resources (`None` without them).
#[cfg(windows)]
fn app_icon(inst: ffi::HINSTANCE, cx: i32, cy: i32) -> ffi::HANDLE {
    // SAFETY: resource id 1 of our own module; `LR_SHARED` reuses the system-owned handle without
    // leaking USER objects across DPI changes or repeated window creation.
    unsafe { ffi::LoadImageW(inst, ffi::IDI_APPICON, ffi::IMAGE_ICON, cx, cy, ffi::LR_DEFAULTCOLOR | ffi::LR_SHARED) }
}

/// Big and small icons of `hwnd` at its DPI, and a dark title bar to match the window.
///
/// # Safety
/// `hwnd` is a live top-level window of this thread.
#[cfg(windows)]
pub unsafe fn dress_window(hwnd: ffi::HWND) {
    use ffi::*;
    let inst = GetModuleHandleW(std::ptr::null());
    let dpi = dpi::for_window(hwnd).max(96);
    let big = app_icon(inst, dpi::metric(SM_CXICON, dpi), dpi::metric(SM_CYICON, dpi));
    let small = app_icon(inst, dpi::metric(SM_CXSMICON, dpi), dpi::metric(SM_CYSMICON, dpi));
    if !big.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG, big as LPARAM);
    }
    if !small.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small as LPARAM);
    }
    let on: BOOL = 1;
    let size = std::mem::size_of::<BOOL>() as u32;
    if DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&on as *const BOOL).cast(), size) < 0 {
        // Windows 10 1809 – 1909 numbered it 19.
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE_OLD, (&on as *const BOOL).cast(), size);
    }
}

#[cfg(windows)]
fn run_window(base: String) {
    use ffi::*;
    use std::ptr::{null, null_mut};
    // SAFETY: plain Win32 window setup and message loop on the main thread.
    unsafe {
        dpi::make_process_aware();
        // ShellExecuteW (opening the permalink) wants a single-threaded apartment.
        CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let lang = strings::lang_of(GetUserDefaultUILanguage());
        let inst = GetModuleHandleW(null());
        let class = wide("NfuaLatencyProbe");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(app::wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst,
            hIcon: app_icon(inst, GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: app_icon(inst, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)),
        };
        if RegisterClassExW(&wc) == 0 {
            return;
        }
        let title = wide(strings::tr(lang, "NFUA Latency Probe"));
        let hwnd = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 960, 680, null_mut(), null_mut(), inst, null_mut());
        if hwnd.is_null() {
            return;
        }
        dress_window(hwnd);
        let dpi = dpi::for_window(hwnd).max(96);
        app::DPI.store(dpi, std::sync::atomic::Ordering::Relaxed);
        let s = dpi as f32 / 96.0;
        // The preferred client size, the whole window inside the monitor's work area.
        let work = app::work_area(hwnd);
        let frame = app::frame_size(dpi);
        let (cw, ch) = layout::initial_client((app::WIN_W, app::WIN_H), s, (work.right - work.left, work.bottom - work.top), frame);
        let (ww, wh) = (cw + frame.0, ch + frame.1);
        let x = work.left + (work.right - work.left - ww).max(0) / 2;
        let y = work.top + (work.bottom - work.top - wh).max(0) / 2;
        SetWindowPos(hwnd, null_mut(), x, y, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
        let input = match input_thread::InputThread::start(hwnd) {
            Ok(t) => t,
            Err(e) => {
                let (text, caption) = (wide(&format!("Cannot start the raw input thread: {e}")), wide("NFUA Latency Probe"));
                MessageBoxW(hwnd, text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR);
                return;
            }
        };
        app::APP.with(|a| *a.borrow_mut() = Some(app::App::new(hwnd, lang, dpi, base, input)));
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // Dropping the window state stops and joins the input thread.
        app::APP.with(|a| a.borrow_mut().take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_demo_flag_is_parsed_strictly() {
        assert_eq!(parse_demo(&a(&[])), None);
        assert_eq!(
            parse_demo(&a(&["--card-demo", "x.png", "--scale", "2", "--lang", "uk", "--validated", "7k9m2x4p"])),
            Some(Ok(DemoArgs { out: "x.png".into(), scale: 2.0, lang: "uk".into(), validated: Some("7k9m2x4p".into()), test_badge: false }))
        );
        assert!(matches!(parse_demo(&a(&["--card-demo"])), Some(Err(_))));
        assert!(matches!(parse_demo(&a(&["--card-demo", "x.png", "--scale", "9"])), Some(Err(_))));
        let bad_id = parse_demo(&a(&["--card-demo", "x.png", "--validated", "../x"])).unwrap().unwrap();
        assert_eq!(bad_id.validated, None);
    }

    #[test]
    fn sample_numbers_carry_a_badge_only_for_an_explicit_test_render() {
        let plain = parse_demo(&a(&["--card-demo", "x.png", "--validated", "7k9m2x4p"])).unwrap().unwrap();
        let sum = demo_summary(&plain);
        assert!(sum.demo && sum.badge_id().is_none(), "no VALIDATED badge on demo numbers");
        assert!(nfua_probe_core::validate::can_validate(&sum).is_err(), "and never submitted");
        let test = parse_demo(&a(&["--card-demo", "x.png", "--validated", "7k9m2x4p", "--test-render-badge"])).unwrap().unwrap();
        assert_eq!(demo_summary(&test).badge_id(), Some("7k9m2x4p"));
    }

    #[test]
    fn the_api_base_is_nfuaos_org_unless_a_loopback_test_base_is_given() {
        use nfua_probe_core::validate::api_base_from_args;
        assert_eq!(api_base_from_args(&a(&[])).unwrap(), "https://nfuaos.org");
        assert_eq!(api_base_from_args(&a(&["--test-api-base", "http://127.0.0.1:8123"])).unwrap(), "http://127.0.0.1:8123");
        assert!(api_base_from_args(&a(&["--test-api-base", "https://evil.example"])).is_err());
    }
}
