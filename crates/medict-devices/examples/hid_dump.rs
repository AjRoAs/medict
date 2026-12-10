//! Lists every HID interface and prints input reports from dictation devices.
//!
//! `cargo run -p medict-devices --example hid_dump [-- --vid 0911]`
//!
//! Without `--vid`, reports are read from devices matching a built-in profile
//! (VID+PID). With `--vid`, from every interface of that vendor. Changed bytes
//! are shown in brackets, followed by the changed bit positions.

use medict_devices::{builtin_profiles, HidApiBackend, HidBackend, RawDevice};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let vid = args
        .iter()
        .position(|a| a == "--vid")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| u16::from_str_radix(v.trim_start_matches("0x"), 16).ok());

    let backend = match HidApiBackend::new() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cannot initialise HID: {e}");
            return;
        }
    };
    let devices = backend.enumerate();
    println!("{} HID interface(s):", devices.len());
    for d in &devices {
        println!(
            "  {:04x}:{:04x} usage_page={:#06x} usage={:#06x} if={} product={:?} serial={:?}",
            d.vendor_id,
            d.product_id,
            d.usage_page,
            d.usage,
            d.interface_number,
            d.product.as_deref().unwrap_or(""),
            d.serial.as_deref().unwrap_or("")
        );
    }

    let profiles = builtin_profiles();
    let targets: Vec<RawDevice> = devices
        .into_iter()
        .filter(|d| match vid {
            Some(v) => d.vendor_id == v,
            None => profiles
                .iter()
                .any(|p| p.vendor_id == d.vendor_id && p.product_ids.contains(&d.product_id)),
        })
        .collect();
    if targets.is_empty() {
        println!("No matching devices to read from.");
        return;
    }

    println!("Reading {} interface(s); Ctrl+C to quit.", targets.len());
    let handles: Vec<_> = targets
        .into_iter()
        .map(|d| {
            let mut handle = match backend.open(&d) {
                Ok(h) => h,
                Err(e) => {
                    println!("  cannot open {} (if {}): {e}", d.path, d.interface_number);
                    return None;
                }
            };
            Some(std::thread::spawn(move || {
                let tag = format!(
                    "{:04x}:{:04x}/if{}",
                    d.vendor_id, d.product_id, d.interface_number
                );
                let mut prev: Vec<u8> = Vec::new();
                let mut buf = [0u8; 256];
                loop {
                    match handle.read_timeout(&mut buf, 100) {
                        Ok(0) => {}
                        Ok(n) => {
                            println!("{tag} {}", format_report(&prev, &buf[..n]));
                            prev = buf[..n].to_vec();
                        }
                        Err(e) => {
                            println!("{tag} read error: {e}");
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }))
        })
        .collect();
    for h in handles.into_iter().flatten() {
        let _ = h.join();
    }
}

fn format_report(prev: &[u8], cur: &[u8]) -> String {
    let mut hex = Vec::new();
    let mut bits = Vec::new();
    for (i, b) in cur.iter().enumerate() {
        let old = prev.get(i).copied().unwrap_or(0);
        if prev.is_empty() || old == *b {
            hex.push(format!("{b:02x}"));
        } else {
            hex.push(format!("[{b:02x}]"));
            for bit in 0..8 {
                if (old ^ b) & (1 << bit) != 0 {
                    let dir = if b & (1 << bit) != 0 { '+' } else { '-' };
                    bits.push(format!("{dir}b{i}.{bit}"));
                }
            }
        }
    }
    if bits.is_empty() {
        hex.join(" ")
    } else {
        format!("{}  {}", hex.join(" "), bits.join(" "))
    }
}
