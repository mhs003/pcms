#![cfg_attr(windows, windows_subsystem = "windows")]

//! `pcms-gui` — the graphical manager for the separate `pcms` CLI.
//!
//! Running this binary with no arguments opens the manager window.
//! It does not add or change any `pcms` subcommand. `-h`/`--help`
//! and `-V`/`--version` print and exit without opening a window;
//! any other argument is an error (exit 2, usage on stderr) and
//! also opens no window.
//!
//! On Windows this is a GUI-subsystem binary, so launching it from
//! Explorer or the Start Menu creates no console window. The
//! help/version/error paths attach to the parent console (or
//! allocate one when there is no parent console, e.g. an Explorer
//! launch with `--help`) so their output is still visible; the
//! normal window path never touches a console.

#[path = "../gui/mod.rs"]
mod gui;

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by the panic hook when the panic is a lost graphics surface.
/// `main` uses it to tell a surface loss apart from any other panic
/// after `catch_unwind` returns.
static SURFACE_LOST: AtomicBool = AtomicBool::new(false);

/// True iff a panic message is a lost graphics surface (Vulkan
/// `ERROR_SURFACE_LOST_KHR` from the GPUI/blade renderer). The GUI
/// cannot draw without a surface, so this is reported plainly
/// instead of as a raw dependency panic.
fn is_surface_lost_panic(message: &str) -> bool {
    message.contains("ERROR_SURFACE_LOST_KHR") || message.contains("surface lost")
}

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(text) = info.payload().downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = info.payload().downcast_ref::<String>() {
        text.clone()
    } else {
        String::new()
    }
}

/// Install a panic hook that reports a lost graphics surface in
/// plain language. Any other panic keeps the default hook (and its
/// backtrace note) untouched.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = panic_message(info);
        if is_surface_lost_panic(&message) {
            SURFACE_LOST.store(true, Ordering::SeqCst);
            eprintln!(
                "pcms-gui: the graphics surface was lost (Vulkan ERROR_SURFACE_LOST_KHR), so the window could not be drawn. Try restarting pcms-gui; if it keeps happening, check the display / Vulkan driver (for example, run under X11 instead of Wayland, or update the GPU driver)."
            );
        } else {
            default_hook(info);
        }
    }));
}

/// What the command line asked for, decided before any window opens.
#[derive(Debug, PartialEq, Eq)]
enum GuiArgs {
    /// No arguments: open the manager window.
    Run,
    /// `-h` / `--help`: print help and exit 0.
    Help,
    /// `-V` / `--version`: print the version and exit 0.
    Version,
    /// Anything else: print this argument plus usage to stderr,
    /// exit 2, and open no window.
    Error(String),
}

/// Pure argument parsing: exactly zero arguments runs the GUI,
/// exactly one help/version flag prints and exits, everything
/// else (unknown flags, positional arguments, extra arguments
/// after a flag, `--`) is an error naming the first bad argument.
fn parse_args<I, S>(args: I) -> GuiArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    match args.as_slice() {
        [] => GuiArgs::Run,
        [flag] if flag == "-h" || flag == "--help" => GuiArgs::Help,
        [flag] if flag == "-V" || flag == "--version" => GuiArgs::Version,
        [flag, ..] if flag == "-h" || flag == "--help" || flag == "-V" || flag == "--version" => {
            GuiArgs::Error(args[1].clone())
        }
        [bad, ..] => GuiArgs::Error(bad.clone()),
    }
}

fn version_line() -> String {
    format!("pcms-gui {}", env!("CARGO_PKG_VERSION"))
}

fn help_text() -> String {
    format!(
        "{version}\n\
         Power Control Manager — graphical manager for pcms\n\
         \n\
         Usage: pcms-gui [OPTIONS]\n\
         \n\
         With no arguments, opens the Power Control Manager window.\n\
         Server actions are delegated to the pcms binary beside\n\
         pcms-gui, or to a pcms found on PATH; the pcms CLI itself\n\
         is unchanged and has no gui subcommand.\n\
         \n\
         Options:\n\
         \x20 -h, --help     Print this help and exit\n\
         \x20 -V, --version  Print the version and exit\n",
        version = version_line()
    )
}

/// Make sure help/version/error output has somewhere to go on
/// Windows, where this GUI-subsystem binary starts with no console.
///
/// If the target stream already has a valid handle (a terminal
/// that inherited one, or a pipe/file redirection), it is left
/// exactly as it is. Otherwise attach to the parent process's
/// console; if there is none (Explorer/Start Menu launch),
/// allocate a fresh console so the output is still visible.
/// Only called on the help/version/error paths, never before
/// opening the window. No-op on other platforms.
#[cfg(windows)]
fn ensure_console(error_stream: bool) {
    use std::ffi::c_void;

    const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12_i32) as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;

    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn SetStdHandle(n_std_handle: u32, handle: *mut c_void) -> i32;
        fn AttachConsole(process_id: u32) -> i32;
        fn AllocConsole() -> i32;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: *mut c_void,
        ) -> *mut c_void;
    }

    let which = if error_stream {
        STD_ERROR_HANDLE
    } else {
        STD_OUTPUT_HANDLE
    };
    // SAFETY: plain Win32 console calls with no borrowed data;
    // the only pointer passed in is a NUL-terminated wide string
    // that lives for the CreateFileW call.
    unsafe {
        let existing = GetStdHandle(which);
        if !existing.is_null() && existing != (-1_isize) as *mut c_void {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
        // Attaching normally installs console std handles; if the
        // target stream still has none, point it at CONOUT$
        // explicitly so the print below cannot be lost.
        let attached = GetStdHandle(which);
        if attached.is_null() || attached == (-1_isize) as *mut c_void {
            let conout: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
            let handle = CreateFileW(
                conout.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_WRITE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if !handle.is_null() && handle != (-1_isize) as *mut c_void {
                SetStdHandle(which, handle);
            }
        }
    }
}

#[cfg(not(windows))]
fn ensure_console(_error_stream: bool) {}

fn main() -> ExitCode {
    match parse_args(std::env::args().skip(1)) {
        GuiArgs::Run => {
            install_panic_hook();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(gui::run));
            if result.is_err() {
                if SURFACE_LOST.load(Ordering::SeqCst) {
                    eprintln!("pcms-gui exited because its graphics surface was lost. Try restarting it; if it keeps happening, check the display / Vulkan driver.");
                }
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        GuiArgs::Help => {
            ensure_console(false);
            print!("{}", help_text());
            let _ = std::io::stdout().flush();
            ExitCode::SUCCESS
        }
        GuiArgs::Version => {
            ensure_console(false);
            println!("{}", version_line());
            let _ = std::io::stdout().flush();
            ExitCode::SUCCESS
        }
        GuiArgs::Error(bad) => {
            ensure_console(true);
            eprintln!("error: unrecognized argument '{bad}'\n");
            eprint!("{}", help_text());
            let _ = std::io::stderr().flush();
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> GuiArgs {
        parse_args(args.iter().copied())
    }

    #[test]
    fn no_args_runs_the_gui() {
        assert_eq!(parse(&[]), GuiArgs::Run);
    }

    #[test]
    fn help_flags() {
        assert_eq!(parse(&["-h"]), GuiArgs::Help);
        assert_eq!(parse(&["--help"]), GuiArgs::Help);
    }

    #[test]
    fn version_flags() {
        assert_eq!(parse(&["-V"]), GuiArgs::Version);
        assert_eq!(parse(&["--version"]), GuiArgs::Version);
    }

    #[test]
    fn unknown_and_positional_args_are_errors() {
        assert_eq!(parse(&["--bogus"]), GuiArgs::Error("--bogus".to_string()));
        assert_eq!(parse(&["gui"]), GuiArgs::Error("gui".to_string()));
        assert_eq!(parse(&["--"]), GuiArgs::Error("--".to_string()));
        assert_eq!(parse(&["-v"]), GuiArgs::Error("-v".to_string()));
    }

    #[test]
    fn extra_args_after_a_flag_are_errors() {
        assert_eq!(
            parse(&["--help", "extra"]),
            GuiArgs::Error("extra".to_string())
        );
        assert_eq!(
            parse(&["--version", "--help"]),
            GuiArgs::Error("--help".to_string())
        );
    }

    #[test]
    fn surface_lost_panic_detection() {
        assert!(is_surface_lost_panic(
            "Aquire image error ERROR_SURFACE_LOST_KHR"
        ));
        assert!(is_surface_lost_panic("the graphics surface lost"));
        assert!(!is_surface_lost_panic("index out of bounds"));
        assert!(!is_surface_lost_panic(""));
    }

    #[test]
    fn help_and_version_text() {
        assert_eq!(
            version_line(),
            format!("pcms-gui {}", env!("CARGO_PKG_VERSION"))
        );
        let help = help_text();
        assert!(help.contains("Power Control Manager"), "{help}");
        assert!(help.contains("Usage: pcms-gui"), "{help}");
        assert!(help.contains("no arguments"), "{help}");
        assert!(help.contains("delegated to the pcms binary"), "{help}");
        assert!(help.contains("--help"), "{help}");
        assert!(help.contains("--version"), "{help}");
    }
}
