//! Operating-system permissions the first-run wizard checks.
//!
//! Only macOS gates the microphone and the keyboard hooks/paste (Accessibility)
//! behind user consent. Windows and Linux have nothing to grant here, so the
//! checks answer `true` and the buttons do nothing.

/// Whether this system asks the user for any permission the wizard can check.
pub const fn required() -> bool {
    cfg!(target_os = "macos")
}

/// The app may record from a microphone.
pub fn microphone_granted() -> bool {
    imp::microphone_granted()
}

/// The app may watch the keyboard and send key presses (macOS Accessibility).
pub fn accessibility_granted() -> bool {
    imp::accessibility_granted()
}

/// Opens the system's microphone privacy page.
pub fn open_microphone_settings() {
    imp::open_microphone_settings()
}

/// Opens the system's Accessibility privacy page.
pub fn open_accessibility_settings() {
    imp::open_accessibility_settings()
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    pub fn microphone_granted() -> bool {
        // SAFETY: `AVMediaTypeAudio` is a constant exported by AVFoundation and
        // the class method only reads the current authorization status.
        unsafe {
            let Some(audio) = AVMediaTypeAudio else {
                return true;
            };
            AVCaptureDevice::authorizationStatusForMediaType(audio)
                == AVAuthorizationStatus::Authorized
        }
    }

    pub fn accessibility_granted() -> bool {
        // SAFETY: a plain query with no arguments.
        unsafe { AXIsProcessTrusted() }
    }

    fn open(pane: &str) {
        let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
        if let Err(e) = std::process::Command::new("open").arg(url).spawn() {
            log::warn!("Opening System Settings: {e}");
        }
    }

    pub fn open_microphone_settings() {
        open("Privacy_Microphone");
    }

    pub fn open_accessibility_settings() {
        open("Privacy_Accessibility");
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn microphone_granted() -> bool {
        true
    }

    pub fn accessibility_granted() -> bool {
        true
    }

    pub fn open_microphone_settings() {}

    pub fn open_accessibility_settings() {}
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn other_systems_need_no_permissions() {
        assert!(!required());
        assert!(microphone_granted() && accessibility_granted());
    }
}
