//! Putting a file (not its path as text) on the clipboard, so it can be pasted into a
//! folder, an email or a chat just like a file copied in Explorer.

use std::path::Path;

use crate::error::{AppError, AppResult};

#[cfg(windows)]
pub fn copy_file(path: &Path) -> AppResult<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };

    /// Clipboard format for a list of files (what Explorer puts there on Ctrl+C).
    const CF_HDROP: u32 = 15;

    /// Header of a CF_HDROP block; the double-NUL-terminated list of wide paths follows it.
    #[repr(C)]
    struct DropFiles {
        files_offset: u32,
        x: i32,
        y: i32,
        non_client: i32,
        wide: i32,
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.extend([0, 0]);
    let header = std::mem::size_of::<DropFiles>();
    let bytes = header + wide.len() * 2;
    let failed = || AppError::msg("Windows would not accept the file on the clipboard.");

    // SAFETY: the block is allocated with room for the header and the path list, written
    // while locked, and either handed to the clipboard (which then owns it) or freed.
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if block.is_null() {
            return Err(failed());
        }
        let ptr = GlobalLock(block) as *mut u8;
        if ptr.is_null() {
            GlobalFree(block);
            return Err(failed());
        }
        ptr.cast::<DropFiles>().write_unaligned(DropFiles {
            files_offset: header as u32,
            x: 0,
            y: 0,
            non_client: 0,
            wide: 1,
        });
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.add(header).cast::<u16>(), wide.len());
        GlobalUnlock(block);

        // Another app can hold the clipboard for a moment; try a few times.
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !opened {
            GlobalFree(block);
            return Err(AppError::msg(
                "The clipboard is busy in another app. Try again.",
            ));
        }
        EmptyClipboard();
        let set = SetClipboardData(CF_HDROP, block);
        CloseClipboard();
        if set.is_null() {
            GlobalFree(block);
            return Err(failed());
        }
    }
    Ok(())
}

/// GTK hands the data over when another app asks for it, so it stays available for as long as
/// Paperlight runs (closing the window only hides it in the tray). Main thread only.
#[cfg(target_os = "linux")]
pub fn copy_file(path: &Path) -> AppResult<()> {
    use gtk::{gdk, glib, TargetEntry, TargetFlags};

    /// What Nautilus, Nemo, Caja and Thunar read: the action, then one address per line.
    const GNOME_FILES: &str = "x-special/gnome-copied-files";
    /// The standard list of files, which Dolphin, browsers and mail apps read.
    const URI_LIST: &str = "text/uri-list";

    if !gtk::is_initialized_main_thread() {
        return Err(AppError::msg("The clipboard isn't available right now."));
    }
    let uri = glib::filename_to_uri(path, None)
        .map_err(|e| AppError::msg(format!("Could not copy the file: {e}")))?;
    let targets = [GNOME_FILES, URI_LIST].map(|t| TargetEntry::new(t, TargetFlags::empty(), 0));
    let accepted = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_with_data(
        &targets,
        move |_, data, _| {
            let target = data.target();
            let text = if target.name() == GNOME_FILES {
                format!("copy\n{uri}")
            } else {
                format!("{uri}\r\n")
            };
            data.set(&target, 8, text.as_bytes());
        },
    );
    if accepted {
        Ok(())
    } else {
        Err(AppError::msg(
            "The system would not accept the file on the clipboard.",
        ))
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn copy_file(_path: &Path) -> AppResult<()> {
    Err(AppError::msg(
        "Copying a file to the clipboard isn't available on this system yet. Drag it instead.",
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Replaces whatever is on the clipboard, so it only runs when asked:
    /// `cargo test copies_a_file_to_the_clipboard -- --ignored`
    #[test]
    #[ignore]
    fn copies_a_file_to_the_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Clipboard test.pdf");
        std::fs::write(&file, b"x").unwrap();
        copy_file(&file).unwrap();
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-Clipboard -Format FileDropList).FullName",
            ])
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&out.stdout);
        assert!(listed.contains("Clipboard test.pdf"), "{listed}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// Asks for one clipboard format the way a file manager would. The answer comes from this
    /// process, so GTK has to keep running while the other program waits for it.
    fn paste(target: &str) -> String {
        let mut asking = Command::new("xclip")
            .args(["-selection", "clipboard", "-o", "-t", target])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while asking.try_wait().unwrap().is_none() {
            assert!(start.elapsed().as_secs() < 10, "no answer for {target}");
            while gtk::events_pending() {
                gtk::main_iteration();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        String::from_utf8(asking.wait_with_output().unwrap().stdout).unwrap()
    }

    /// Needs a display and xclip, so it only runs when asked (CI does):
    /// `xvfb-run cargo test copies_a_file_to_the_clipboard -- --ignored`
    #[test]
    #[ignore]
    fn copies_a_file_to_the_clipboard() {
        gtk::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Café & notes 100%.pdf");
        std::fs::write(&file, b"x").unwrap();
        copy_file(&file).unwrap();

        let list = paste("text/uri-list");
        let uri = list.strip_suffix("\r\n").unwrap();
        let (back, _) = gtk::glib::filename_from_uri(uri).unwrap();
        assert_eq!(back, file);
        assert_eq!(
            paste("x-special/gnome-copied-files"),
            format!("copy\n{uri}")
        );
    }
}
