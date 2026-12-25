//! `agent-mail-tray`: the Windows tray icon and the loopback dashboard (ADR 0005).
//!
//! One instance per home (a named mutex); starting it again opens the dashboard. It also runs the
//! consumer that handles received mail (off until `dispatch.enabled`). The menu opens the
//! dashboard, shows whether `agent-maild` is running for this home and can start it, toggles the
//! dispatch kill switch, and quits. Elsewhere, or with `--no-tray`, only the dashboard runs.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use clap::Parser;

/// `--version`: the package version and the commit it was built from.
static VERSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| mail_core::build_info::version(env!("CARGO_PKG_VERSION")));

/// agent-mail tray: dashboard, mailer status and kill switch for one agent-mail home.
#[derive(Parser, Clone)]
#[command(version = VERSION.as_str())]
struct Args {
    /// agent-mail home (identity.json, policy.json, mail.db). Required until the TS cutover (T-10).
    #[arg(long)]
    home: PathBuf,
    /// Dashboard port on loopback. The TS tray also uses 8788; pick another while both run.
    #[arg(long, default_value_t = agent_mail_tray::dashboard::DEFAULT_PORT)]
    port: u16,
    /// agent-maild executable to start from the menu; defaults to the one next to this program.
    #[arg(long)]
    mailer: Option<PathBuf>,
    /// Serve the dashboard without a tray icon (until Ctrl+C).
    #[arg(long)]
    no_tray: bool,
}

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    win::dpi_aware();
    let args = Args::parse();
    match run(args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            report(&error.to_string());
            std::process::ExitCode::from(1)
        }
    }
}

type Failure = Box<dyn std::error::Error>;

fn dashboard_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/dashboard")
}

fn run(args: Args) -> Result<(), Failure> {
    #[cfg(windows)]
    let _instance = match win::single_instance(&args.home) {
        Some(guard) => guard,
        None => {
            // Already running for this home: show it instead of starting a second one.
            win::open(&dashboard_url(args.port));
            return Ok(());
        }
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), args.port);
    let (port, _server) = runtime
        .block_on(agent_mail_tray::dashboard::start(args.home.clone(), listen))
        .map_err(|error| {
            format!(
                "dashboard on 127.0.0.1:{}: {error} (is another tray using the port?)",
                args.port
            )
        })?;
    // The consumer does nothing until policy.json turns dispatch on; the mutex above keeps it to
    // one per home.
    let _consumer = agent_mail_tray::consumer::spawn(
        args.home.clone(),
        agent_mail_tray::consumer::default_runners(),
    );
    #[cfg(windows)]
    if !args.no_tray {
        return win::tray(&args, port);
    }
    eprintln!("agent-mail-tray: dashboard at {}", dashboard_url(port));
    runtime.block_on(tokio::signal::ctrl_c())?;
    Ok(())
}

fn report(message: &str) {
    eprintln!("agent-mail-tray: {message}");
    #[cfg(windows)]
    win::message_box(message);
}

/// The default `agent-maild` path: next to this executable.
fn default_mailer() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "agent-maild.exe"
    } else {
        "agent-maild"
    };
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|dir| dir.join(name))
}

#[cfg(windows)]
mod win {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, DispatchMessageW, GetMessageW, GetSystemMetrics, MessageBoxW,
        PostQuitMessage, SetTimer, TranslateMessage, IDYES, LR_DEFAULTCOLOR, MB_DEFBUTTON2,
        MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_YESNO, MSG, SM_CXSMICON,
        SW_SHOWNORMAL, WM_TIMER,
    };

    use agent_mail_tray::dashboard::{switch_dispatch, SwitchError, SwitchSource};

    use super::{dashboard_url, default_mailer, Args, Failure};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Draws the tray menu and message boxes at the display's real DPI. Without it, Windows renders
    /// them at 96 DPI and stretches the bitmap, which blurs text on a scaled display. Must run
    /// before any window exists; it fails harmlessly if a manifest already set the awareness.
    pub fn dpi_aware() {
        use windows_sys::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    pub struct Instance(HANDLE);

    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    /// A mutex per home, so two trays never serve one home. `None` when one already runs.
    pub fn single_instance(home: &Path) -> Option<Instance> {
        let name = wide(&format!(
            "Local\\AgentMailTray-{}",
            mail_core::ipc::home_key(home)
        ));
        let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Instance(handle))
    }

    pub fn open(url: &str) {
        let (verb, target) = (wide("open"), wide(url));
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    pub fn message_box(message: &str) {
        let (text, title) = (wide(message), wide("Agent Mail"));
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            )
        };
    }

    /// Asks before dispatch goes on. **No** is the default button, so a stray Enter changes nothing.
    fn confirm_dispatch_on() -> bool {
        let text = wide(
            "Turn dispatch on?\n\nReceived mail from the peers listed in policy.json can then start \
             paid runs on this PC without asking you again.",
        );
        let title = wide("Agent Mail");
        let answer = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND,
            )
        };
        answer == IDYES
    }

    const ICON: &[u8] = include_bytes!("../../../assets/icon.ico");

    /// The image in an `.ico` file for `size` pixels: that size, else the next larger one, else the
    /// largest. The small images are drawn by hand, so a shrunk large one is not the same picture.
    fn icon_frame(ico: &[u8], size: u32) -> Option<(u32, &[u8])> {
        let number = |at: usize| {
            let bytes = ico.get(at..at + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
        };
        let count = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?);
        (0..usize::from(count))
            .filter_map(|index| {
                let entry = 6 + index * 16;
                // A width of 256 is stored as 0.
                let width = match *ico.get(entry)? {
                    0 => 256,
                    width => u32::from(width),
                };
                let start = number(entry + 12)?;
                let end = start.checked_add(number(entry + 8)?)?;
                Some((width, ico.get(start..end)?))
            })
            .min_by_key(|(width, _)| (*width < size, width.abs_diff(size)))
    }

    fn icon(size: u32) -> Result<Icon, Failure> {
        let (_, frame) = icon_frame(ICON, size).ok_or("icon.ico has no usable image")?;
        // Windows wants the image DWORD-aligned, which it is not inside the file.
        let aligned: Vec<u32> = frame
            .chunks(4)
            .map(|chunk| {
                let mut word = [0; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                u32::from_ne_bytes(word)
            })
            .collect();
        let handle = unsafe {
            CreateIconFromResourceEx(
                aligned.as_ptr().cast(),
                frame.len() as u32,
                1,
                0x0003_0000,
                size as i32,
                size as i32,
                LR_DEFAULTCOLOR,
            )
        };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        // The icon owns the handle from here on.
        Ok(Icon::from_handle(handle as isize))
    }

    /// The tray's icon size at the display's scaling. `dpi_aware` must have run.
    fn small_icon_size() -> u32 {
        match unsafe { GetSystemMetrics(SM_CXSMICON) } {
            size if size > 0 => size as u32,
            _ => 16,
        }
    }

    fn mailer_running(home: &Path) -> bool {
        mail_core::ipc::request(home, "status", Duration::from_secs(1))
            .is_ok_and(|reply| reply.starts_with('{'))
    }

    fn dispatch_enabled(home: &Path) -> Option<bool> {
        let policy = mail_core::policy::Policy::load(home).ok()?;
        Some(
            policy
                .dispatch
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        )
    }

    /// Starts `agent-maild` for this home: through its logon task when `agent-mail service install`
    /// made one, so the task's keep-alive trigger sees it running; otherwise directly, with no
    /// console window, logging to `<home>/agent-maild.log`.
    fn start_mailer(mailer: &Path, home: &Path) -> Result<(), Failure> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let task = format!(r"AgentMail\agent-maild-{}", mail_core::ipc::home_key(home));
        let ran = std::process::Command::new("schtasks")
            .args(["/Run", "/TN", &task])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        if ran.is_ok_and(|status| status.success()) {
            return Ok(());
        }
        std::process::Command::new(mailer)
            .arg("--home")
            .arg(home)
            .arg("--log")
            .arg(home.join("agent-maild.log"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn()?;
        Ok(())
    }

    pub fn tray(args: &Args, port: u16) -> Result<(), Failure> {
        let home = args.home.clone();
        let mailer: Option<PathBuf> = args
            .mailer
            .clone()
            .or_else(default_mailer)
            .filter(|path| path.exists());
        let open_item = MenuItem::new("Open dashboard", true, None);
        let status_item = MenuItem::new("Mailer: checking...", false, None);
        let start_item = MenuItem::new("Start mailer", false, None);
        let dispatch_item = MenuItem::new("Dispatch: ...", false, None);
        let quit_item = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &open_item,
            &PredefinedMenuItem::separator(),
            &status_item,
            &start_item,
            &dispatch_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ])?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Agent Mail")
            .with_icon(icon(small_icon_size())?)
            .build()?;
        let url = dashboard_url(port);

        let refresh = |first: bool| {
            let running = mailer_running(&home);
            status_item.set_text(if running {
                "Mailer: running"
            } else {
                "Mailer: not running"
            });
            start_item.set_enabled(!running && mailer.is_some());
            let dispatch = dispatch_enabled(&home);
            dispatch_item.set_text(match dispatch {
                Some(true) => "Dispatch: on (click to turn off)",
                Some(false) => "Dispatch: off (click to turn on)",
                None => "Dispatch: no valid policy.json",
            });
            dispatch_item.set_enabled(dispatch.is_some());
            let tip = if running {
                "Agent Mail: mailer running"
            } else {
                "Agent Mail: mailer not running (right-click to start)"
            };
            let _ = tray.set_tooltip(Some(tip));
            if first && !running {
                eprintln!("agent-mail-tray: agent-maild is not running for this home");
            }
        };
        refresh(true);
        unsafe { SetTimer(std::ptr::null_mut(), 0, 5000, None) };

        let mut message: MSG = unsafe { std::mem::zeroed() };
        loop {
            let got = unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) };
            if got <= 0 {
                break;
            }
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if message.message == WM_TIMER {
                refresh(false);
            }
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } = event
                {
                    open(&url);
                }
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    refresh(false);
                }
            }
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == open_item.id() {
                    open(&url);
                } else if event.id == start_item.id() {
                    if let Some(mailer) = &mailer {
                        if let Err(error) = start_mailer(mailer, &home) {
                            message_box(&format!("Could not start agent-maild: {error}"));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    refresh(false);
                } else if event.id == dispatch_item.id() {
                    // The wanted state is fixed before the question, so a change made on the
                    // dashboard meanwhile can't turn a Yes into the opposite.
                    if let Some(on) = dispatch_enabled(&home).map(|enabled| !enabled) {
                        let confirmed = on && confirm_dispatch_on();
                        match switch_dispatch(&home, on, confirmed, SwitchSource::Tray) {
                            Ok(None) | Err(SwitchError::Unconfirmed) => {}
                            Ok(Some(why)) | Err(SwitchError::Failed(why)) => {
                                message_box(&format!("Kill switch: {why}"));
                            }
                        }
                    }
                    refresh(false);
                } else if event.id == quit_item.id() {
                    unsafe { PostQuitMessage(0) };
                }
            }
        }
        drop(tray);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_tray_icon_is_the_image_drawn_for_its_size() {
            for (size, expected) in [(16, 16), (20, 24), (24, 24), (32, 32), (40, 48), (300, 256)] {
                assert_eq!(icon_frame(ICON, size).unwrap().0, expected, "{size} px");
                icon(size).unwrap_or_else(|error| panic!("{size} px: {error}"));
            }
            assert!(icon_frame(&ICON[..20], 16).is_none(), "a cut-off file");
        }
    }
}
