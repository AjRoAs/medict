//! Live HID layer: enumeration poll, one reader thread per open device, LEDs.
//!
//! The real backend wraps `hidapi` ([`HidApiBackend`]); tests and tools use the
//! [`HidBackend`]/[`HidHandle`] seam. Byte conventions follow
//! [`crate::profile`]: reports are passed to [`Decoder::feed`] exactly as
//! hidapi returns them, and LED reports are written as stored in the profile
//! (report-ID byte first).

use crate::{Decoder, DeviceEvent, DeviceId, DeviceInfo, DeviceProfile, Led, LedSpec};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const READ_TIMEOUT_MS: i32 = 100;
/// Half a period of a LED blinked by the monitor (`LedSpec::blink`).
const BLINK_INTERVAL: Duration = Duration::from_millis(500);
const MAX_REPORT: usize = 256;

/// One HID interface as reported by enumeration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDevice {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub interface_number: i32,
    pub serial: Option<String>,
    pub product: Option<String>,
}

impl RawDevice {
    /// `"{vid:04x}:{pid:04x}:{serial|path}"`.
    pub fn id(&self) -> DeviceId {
        let tail = self
            .serial
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.path);
        format!("{:04x}:{:04x}:{}", self.vendor_id, self.product_id, tail)
    }
}

/// An open HID interface.
pub trait HidHandle: Send {
    /// Read one input report, waiting at most `timeout_ms`. `Ok(0)` = timeout.
    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, String>;
    /// Write an output report (report-ID byte first, `0x00` if unnumbered).
    fn write(&mut self, data: &[u8]) -> Result<usize, String>;
}

/// Test seam over the HID stack.
pub trait HidBackend: Send + Sync {
    fn enumerate(&self) -> Vec<RawDevice>;
    fn open(&self, device: &RawDevice) -> Result<Box<dyn HidHandle>, String>;
}

/// Real backend over `hidapi`.
pub struct HidApiBackend {
    api: Mutex<hidapi::HidApi>,
}

impl HidApiBackend {
    pub fn new() -> Result<Self, String> {
        let api = hidapi::HidApi::new().map_err(|e| e.to_string())?;
        Ok(Self {
            api: Mutex::new(api),
        })
    }
}

struct RealHandle(hidapi::HidDevice);

impl HidHandle for RealHandle {
    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, String> {
        self.0
            .read_timeout(buf, timeout_ms)
            .map_err(|e| e.to_string())
    }
    fn write(&mut self, data: &[u8]) -> Result<usize, String> {
        self.0.write(data).map_err(|e| e.to_string())
    }
}

impl HidBackend for HidApiBackend {
    fn enumerate(&self) -> Vec<RawDevice> {
        let mut api = lock(&self.api);
        if api.refresh_devices().is_err() {
            return Vec::new();
        }
        api.device_list()
            .map(|d| RawDevice {
                path: d.path().to_string_lossy().into_owned(),
                vendor_id: d.vendor_id(),
                product_id: d.product_id(),
                usage_page: d.usage_page(),
                usage: d.usage(),
                interface_number: d.interface_number(),
                serial: d.serial_number().map(str::to_owned),
                product: d.product_string().map(str::to_owned),
            })
            .collect()
    }

    fn open(&self, device: &RawDevice) -> Result<Box<dyn HidHandle>, String> {
        let path = std::ffi::CString::new(device.path.as_bytes()).map_err(|e| e.to_string())?;
        let api = lock(&self.api);
        let dev = api.open_path(&path).map_err(|e| e.to_string())?;
        Ok(Box::new(RealHandle(dev)))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// First profile matching VID+PID and, when set, the usage page.
fn match_profile<'a>(profiles: &'a [DeviceProfile], d: &RawDevice) -> Option<&'a DeviceProfile> {
    profiles.iter().find(|p| {
        p.vendor_id == d.vendor_id
            && p.product_ids.contains(&d.product_id)
            && p.usage_page.is_none_or(|u| u == d.usage_page)
    })
}

struct Entry {
    info: DeviceInfo,
    path: String,
    buttons: Vec<crate::DictationButton>,
    led_tx: Sender<LedSpec>,
    leds: Vec<LedSpec>,
}

#[derive(Default)]
struct Shared {
    devices: Mutex<HashMap<DeviceId, Entry>>,
    readers: Mutex<Vec<JoinHandle<()>>>,
}

/// Watches for dictation microphones and reports their events.
pub struct DeviceMonitor {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    wake: Sender<()>,
    poller: Mutex<Option<JoinHandle<()>>>,
}

impl DeviceMonitor {
    /// Start monitoring with the real hidapi backend. If hidapi cannot
    /// initialise, the monitor runs but never sees a device.
    pub fn start(
        profiles: Vec<DeviceProfile>,
        diagnostic: Arc<AtomicBool>,
    ) -> (DeviceMonitor, Receiver<DeviceEvent>) {
        let backend: Arc<dyn HidBackend> = match HidApiBackend::new() {
            Ok(b) => Arc::new(b),
            Err(_) => Arc::new(NoBackend),
        };
        Self::start_with_backend(backend, profiles, diagnostic)
    }

    pub fn start_with_backend(
        backend: Arc<dyn HidBackend>,
        profiles: Vec<DeviceProfile>,
        diagnostic: Arc<AtomicBool>,
    ) -> (DeviceMonitor, Receiver<DeviceEvent>) {
        Self::start_inner(backend, profiles, diagnostic, POLL_INTERVAL)
    }

    fn start_inner(
        backend: Arc<dyn HidBackend>,
        profiles: Vec<DeviceProfile>,
        diagnostic: Arc<AtomicBool>,
        interval: Duration,
    ) -> (DeviceMonitor, Receiver<DeviceEvent>) {
        let (events_tx, events_rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let shared = Arc::new(Shared::default());
        let stop = Arc::new(AtomicBool::new(false));

        let poller = {
            let (shared, stop) = (shared.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    poll_once(&backend, &profiles, &shared, &stop, &diagnostic, &events_tx);
                    match wake_rx.recv_timeout(interval) {
                        Err(RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
            })
        };

        (
            DeviceMonitor {
                shared,
                stop,
                wake: wake_tx,
                poller: Mutex::new(Some(poller)),
            },
            events_rx,
        )
    }

    /// Show `led` on `device`. Returns `false` (no-op) if the device is
    /// unknown/disconnected or its profile has no report for that LED.
    pub fn set_led(&self, device: &DeviceId, led: Led) -> bool {
        let devices = lock(&self.shared.devices);
        let Some(entry) = devices.get(device) else {
            return false;
        };
        let Some(spec) = entry.leds.iter().find(|l| l.led == led) else {
            return false;
        };
        entry.led_tx.send(spec.clone()).is_ok()
    }

    pub fn connected(&self) -> Vec<DeviceInfo> {
        let mut v: Vec<_> = lock(&self.shared.devices)
            .values()
            .map(|e| e.info.clone())
            .collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// HID interfaces and supported controls for the settings diagnostic.
    pub fn interfaces(&self) -> Vec<(String, Vec<crate::DictationButton>)> {
        lock(&self.shared.devices)
            .values()
            .map(|e| (e.path.clone(), e.buttons.clone()))
            .collect()
    }

    /// Turn every LED off, stop all threads and wait for them (about one read
    /// timeout at most). Later LED changes do nothing. May be called again.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.wake.send(());
        if let Some(h) = lock(&self.poller).take() {
            let _ = h.join();
        }
        let readers: Vec<_> = lock(&self.shared.readers).drain(..).collect();
        for h in readers {
            let _ = h.join();
        }
    }
}

impl Drop for DeviceMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

struct NoBackend;
impl HidBackend for NoBackend {
    fn enumerate(&self) -> Vec<RawDevice> {
        Vec::new()
    }
    fn open(&self, _: &RawDevice) -> Result<Box<dyn HidHandle>, String> {
        Err("HID unavailable".into())
    }
}

fn poll_once(
    backend: &Arc<dyn HidBackend>,
    profiles: &[DeviceProfile],
    shared: &Arc<Shared>,
    stop: &Arc<AtomicBool>,
    diagnostic: &Arc<AtomicBool>,
    events: &Sender<DeviceEvent>,
) {
    lock(&shared.readers).retain(|h| !h.is_finished());
    for raw in backend.enumerate() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(profile) = match_profile(profiles, &raw) else {
            continue;
        };
        let id = raw.id();
        if lock(&shared.devices).contains_key(&id) {
            continue;
        }
        let Ok(handle) = backend.open(&raw) else {
            continue;
        };
        let info = DeviceInfo {
            id: id.clone(),
            name: raw.product.clone().unwrap_or_else(|| profile.name.clone()),
            vendor_id: raw.vendor_id,
            product_id: raw.product_id,
            serial: raw.serial.clone().filter(|s| !s.is_empty()),
            profile: profile.name.clone(),
            verified: profile.verified,
        };
        let (led_tx, led_rx) = mpsc::channel();
        lock(&shared.devices).insert(
            id.clone(),
            Entry {
                info: info.clone(),
                path: raw.path.clone(),
                buttons: profile.buttons.iter().map(|b| b.button).collect(),
                led_tx,
                leds: profile.leds.clone(),
            },
        );
        let _ = events.send(DeviceEvent::Connected(info));

        let ctx = ReaderCtx {
            id,
            handle,
            decoder: Decoder::new(profile),
            led_rx,
            off: profile
                .leds
                .iter()
                .find(|l| l.led == Led::Off)
                .map(|l| l.report.clone()),
            shared: shared.clone(),
            stop: stop.clone(),
            diagnostic: diagnostic.clone(),
            events: events.clone(),
        };
        let h = std::thread::spawn(move || ctx.run());
        lock(&shared.readers).push(h);
    }
}

struct ReaderCtx {
    id: DeviceId,
    handle: Box<dyn HidHandle>,
    decoder: Decoder,
    led_rx: Receiver<LedSpec>,
    /// The profile's `Off` report.
    off: Option<Vec<u8>>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    diagnostic: Arc<AtomicBool>,
    events: Sender<DeviceEvent>,
}

impl ReaderCtx {
    fn run(mut self) {
        let mut buf = [0u8; MAX_REPORT];
        // The report being blinked, whether it is lit, and since when.
        let mut blink: Option<(Vec<u8>, bool, Instant)> = None;
        let failed = loop {
            if self.stop.load(Ordering::Relaxed) {
                break false;
            }
            while let Ok(spec) = self.led_rx.try_recv() {
                let written = self.handle.write(&spec.report);
                blink = spec.blink.then(|| (spec.report, true, Instant::now()));
                if written.is_err() {
                    break;
                }
            }
            if let (Some((report, lit, since)), Some(off)) = (&mut blink, &self.off) {
                if since.elapsed() >= BLINK_INTERVAL {
                    *lit = !*lit;
                    *since = Instant::now();
                    let _ = self.handle.write(if *lit { report } else { off });
                }
            }
            match self.handle.read_timeout(&mut buf, READ_TIMEOUT_MS) {
                Ok(0) => {}
                Ok(n) => {
                    let report = &buf[..n];
                    if self.diagnostic.load(Ordering::Relaxed) {
                        let _ = self.events.send(DeviceEvent::RawReport {
                            device: self.id.clone(),
                            bytes: report.to_vec(),
                        });
                    }
                    for (button, pressed) in self.decoder.feed(report) {
                        let _ = self.events.send(DeviceEvent::Button {
                            device: self.id.clone(),
                            button,
                            pressed,
                        });
                    }
                }
                Err(_) => break true,
            }
        };
        if !failed {
            // Stopping: the device would keep (or keep blinking) its LED.
            if let Some(off) = &self.off {
                let _ = self.handle.write(off);
            }
        }
        // Disconnected goes out before the device leaves the list: once it is
        // gone, the scan may see it again and send Connected, which must not
        // overtake this Disconnected.
        if failed {
            let _ = self.events.send(DeviceEvent::Disconnected(self.id.clone()));
        }
        lock(&self.shared.devices).remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{builtin_profiles, DictationButton};
    use std::collections::VecDeque;

    type ReadResult = Result<Vec<u8>, String>;

    #[derive(Clone, Default)]
    struct Script {
        reports: Arc<Mutex<VecDeque<ReadResult>>>,
        written: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    struct FakeHandle(Script);
    impl HidHandle for FakeHandle {
        fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, String> {
            let next = lock(&self.0.reports).pop_front();
            match next {
                Some(Ok(r)) => {
                    buf[..r.len()].copy_from_slice(&r);
                    Ok(r.len())
                }
                Some(Err(e)) => Err(e),
                None => {
                    std::thread::sleep(Duration::from_millis(timeout_ms as u64 / 10));
                    Ok(0)
                }
            }
        }
        fn write(&mut self, data: &[u8]) -> Result<usize, String> {
            lock(&self.0.written).push(data.to_vec());
            Ok(data.len())
        }
    }

    #[derive(Default)]
    struct FakeBackend {
        present: Mutex<Vec<RawDevice>>,
        script: Script,
    }
    impl HidBackend for FakeBackend {
        fn enumerate(&self) -> Vec<RawDevice> {
            lock(&self.present).clone()
        }
        fn open(&self, _: &RawDevice) -> Result<Box<dyn HidHandle>, String> {
            Ok(Box::new(FakeHandle(self.script.clone())))
        }
    }

    fn mike(usage_page: u16) -> RawDevice {
        RawDevice {
            path: "path-1".into(),
            vendor_id: 0x0911,
            product_id: 0x0c1c,
            usage_page,
            usage: 1,
            interface_number: 3,
            serial: Some("SN1".into()),
            product: Some("SpeechMike".into()),
        }
    }

    fn start(
        backend: &Arc<FakeBackend>,
        diag: bool,
    ) -> (DeviceMonitor, Receiver<DeviceEvent>, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(diag));
        let (m, rx) = DeviceMonitor::start_inner(
            backend.clone(),
            builtin_profiles(),
            flag.clone(),
            Duration::from_millis(20),
        );
        (m, rx, flag)
    }

    const T: Duration = Duration::from_secs(3);
    const ID: &str = "0911:0c1c:SN1";

    fn expect_connected(rx: &Receiver<DeviceEvent>) {
        assert!(matches!(
            rx.recv_timeout(T).unwrap(),
            DeviceEvent::Connected(_)
        ));
    }

    #[test]
    fn hotplug_emits_connected() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, _) = start(&b, false);
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        // Wrong usage page is ignored.
        lock(&b.present).push(mike(0x01));
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        lock(&b.present).clear();
        lock(&b.present).push(mike(0xFFA0));
        match rx.recv_timeout(T).unwrap() {
            DeviceEvent::Connected(i) => {
                assert_eq!(i.id, ID);
                assert!(!i.verified);
                assert_eq!(i.serial.as_deref(), Some("SN1"));
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(m.connected().len(), 1);
        m.stop();
    }

    #[test]
    fn button_events_from_reports() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, _) = start(&b, false);
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        let mut press = vec![0u8; 9];
        press[8] = 0x01;
        lock(&b.script.reports).push_back(Ok(press));
        lock(&b.script.reports).push_back(Ok(vec![0u8; 9]));
        assert_eq!(
            rx.recv_timeout(T).unwrap(),
            DeviceEvent::Button {
                device: ID.into(),
                button: DictationButton::Record,
                pressed: true
            }
        );
        assert_eq!(
            rx.recv_timeout(T).unwrap(),
            DeviceEvent::Button {
                device: ID.into(),
                button: DictationButton::Record,
                pressed: false
            }
        );
        m.stop();
    }

    #[test]
    fn disconnect_emits_event() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, _) = start(&b, false);
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        lock(&b.script.reports).push_back(Err("unplugged".into()));
        lock(&b.present).clear();
        assert_eq!(
            rx.recv_timeout(T).unwrap(),
            DeviceEvent::Disconnected(ID.into())
        );
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        assert!(m.connected().is_empty());
        // Replug => Connected again.
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        m.stop();
    }

    #[test]
    fn diagnostic_emits_raw() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, flag) = start(&b, true);
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        lock(&b.script.reports).push_back(Ok(vec![1, 2, 3]));
        assert_eq!(
            rx.recv_timeout(T).unwrap(),
            DeviceEvent::RawReport {
                device: ID.into(),
                bytes: vec![1, 2, 3]
            }
        );
        flag.store(false, Ordering::Relaxed);
        lock(&b.script.reports).push_back(Ok(vec![4]));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        m.stop();
    }

    #[test]
    fn set_led_writes_profile_report_and_ignores_unknown() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, _) = start(&b, false);
        assert!(!m.set_led(&ID.to_string(), Led::Record));
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        assert!(!m.set_led(&"nope".to_string(), Led::Record));
        assert!(!m.set_led(&ID.to_string(), Led::Insert)); // no LedSpec
        assert!(m.set_led(&ID.to_string(), Led::Record));
        let expected = builtin_profiles()[0]
            .leds
            .iter()
            .find(|l| l.led == Led::Record)
            .unwrap()
            .report
            .clone();
        let t0 = Instant::now();
        while lock(&b.script.written).is_empty() && t0.elapsed() < T {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&b.script.written)[0], expected);
        m.stop();
    }

    #[test]
    fn stop_turns_the_led_off_last() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, _) = start(&b, false);
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        assert!(m.set_led(&ID.to_string(), Led::Standby));
        m.stop();
        let off = [0x00, 0x02, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(lock(&b.script.written).last().unwrap(), &off);
        assert!(!m.set_led(&ID.to_string(), Led::Standby));
    }

    #[test]
    fn led_without_hardware_blink_alternates_with_off() {
        let b = Arc::new(FakeBackend::default());
        let (m, rx, _) = start(&b, false);
        lock(&b.present).push(RawDevice {
            vendor_id: 0x0554,
            product_id: 0x1001,
            ..mike(0x01)
        });
        expect_connected(&rx);
        let id = m.connected()[0].id.clone();
        assert!(m.set_led(&id, Led::Standby));
        let t0 = Instant::now();
        while lock(&b.script.written).len() < 3 && t0.elapsed() < T {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (green, off) = (vec![0x00, 0x02], vec![0x00, 0x00]);
        assert_eq!(lock(&b.script.written)[..3], [green.clone(), off, green]);
        // Another LED ends the blinking.
        assert!(m.set_led(&id, Led::Record));
        std::thread::sleep(BLINK_INTERVAL * 2);
        assert_eq!(lock(&b.script.written).last().unwrap(), &[0x00, 0x01]);
        m.stop();
    }

    #[test]
    fn stop_joins_threads_quickly() {
        let b = Arc::new(FakeBackend::default());
        let flag = Arc::new(AtomicBool::new(false));
        // Real 1 s poll interval: stop must not wait for it.
        let (m, rx) = DeviceMonitor::start_with_backend(b.clone(), builtin_profiles(), flag);
        lock(&b.present).push(mike(0xFFA0));
        expect_connected(&rx);
        let t = Instant::now();
        m.stop();
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "{:?}",
            t.elapsed()
        );
    }
}
