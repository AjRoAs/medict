//! Local dictation device diagnostics. An open interface is not evidence
//! that an application acted on a particular button.
#[derive(Default)]
pub struct Usage {
    pub clients: Vec<String>,
    pub candidates: Vec<String>,
    pub known: bool,
}

#[cfg(not(windows))]
pub fn inspect(_: &[String]) -> Usage {
    Usage::default()
}

#[cfg(windows)]
pub fn inspect(paths: &[String]) -> Usage {
    use std::collections::BTreeSet;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;

    let mut usage = Usage::default();
    if paths.is_empty() {
        return usage;
    }
    let mut ids = BTreeSet::new();
    usage.known = true;
    for path in paths {
        if let Some(pids) = device_clients(path) {
            ids.extend(pids.into_iter().filter(|&pid| pid != std::process::id()));
        } else {
            usage.known = false;
        }
    }
    // Resolve device PIDs and identify known dictation utilities separately.
    // Never open another process or inspect its data.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Usage::default();
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snapshot, &mut entry);
        while ok != 0 {
            let n = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..n]);
            if ids.remove(&entry.th32ProcessID) {
                usage.clients.push(exe);
            } else {
                let candidate = match exe.to_ascii_lowercase().as_str() {
                    "pdcc.exe" => Some("Philips Device Control Center (PDCC.exe)"),
                    "speechcontrol.exe" => Some("Philips SpeechControl"),
                    "natspeak.exe" => Some("Dragon (natspeak.exe)"),
                    "powerscribe.exe" => Some("PowerScribe"),
                    "speechmikecontrol.exe" => Some("SpeechMike Control"),
                    _ => None,
                };
                if let Some(name) = candidate {
                    usage.candidates.push(name.to_owned());
                }
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    usage.known &= ids.is_empty();
    for names in [&mut usage.clients, &mut usage.candidates] {
        names.sort();
        names.dedup();
    }
    usage
}

/// Ask Windows for clients of this exact HID interface. Some drivers return
/// success with an empty buffer. Require the known medict handle as a control.
#[cfg(windows)]
fn device_clients(path: &str) -> Option<Vec<u32>> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Wdk::Storage::FileSystem::{
        FileProcessIdsUsingFileInformation, NtQueryInformationFile,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let handle = std::fs::OpenOptions::new().access_mode(0).open(path).ok()?;
    let mut status = IO_STATUS_BLOCK::default();
    // ULONG count, then an aligned array of ULONG_PTR process IDs.
    let mut buf = [0usize; 129];
    // SAFETY: a synchronous, owned handle and an aligned output buffer valid
    // for the duration of the query. Only read entries the driver returned.
    let result = unsafe {
        NtQueryInformationFile(
            handle.as_raw_handle(),
            &mut status,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            FileProcessIdsUsingFileInformation,
        )
    };
    if result != 0 {
        return None;
    }
    let count = buf[0] as u32 as usize;
    if count >= buf.len() || status.Information < (count + 1) * std::mem::size_of::<usize>() {
        return None;
    }
    let ids: Vec<_> = buf[1..1 + count].iter().map(|&id| id as u32).collect();
    ids.contains(&std::process::id()).then_some(ids)
}
