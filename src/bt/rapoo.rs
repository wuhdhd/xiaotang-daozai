//! Read unsolicited battery reports from selected Rapoo 2.4 GHz receivers.
//! Protocol references: https://github.com/zbndev/rapoo_battery and
//! https://github.com/wushuai0802/myfinder-device-battery/blob/3d8958f/docs/compatibility.md
use super::{BatteryReading, BatterySource, Device, DeviceKind};
use std::{collections::BTreeMap, time::Instant};
use windows::{
    core::{Result, PCWSTR},
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, HumanInterfaceDevice::*},
        Foundation::{CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ, HANDLE},
        Storage::FileSystem::{
            CreateFileW, ReadFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        System::{
            Threading::CreateEventW,
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        },
    },
};

const USB_PREFIX: &str = r"USB\VID_24AE&PID_";
const HID_PREFIX: &str = r"\\?\HID#VID_24AE&PID_";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    Vt,
    LegacyVt,
    Mt560,
}

impl Protocol {
    fn identify(pid: u16) -> Option<(Self, &'static str)> {
        // IDs from published hardware reports. 1470 was also verified on Windows
        // using this reader; the remaining receivers still need Daozai field tests.
        Some(match pid {
            0x1470 => (Self::Vt, "雷柏 VT7 MAX MASTER V2"),
            0x1410 => (Self::Vt, "雷柏 VT0"),
            0x1411 => (Self::Vt, "雷柏 VT3S"),
            0x1412 => (Self::Vt, "雷柏 VT3"),
            0x1417 => (Self::Vt, "雷柏 VT 无线鼠标"),
            0x1421 => (Self::Vt, "雷柏 VT3S MAX"),
            0x1462 => (Self::Vt, "雷柏 VT3 V2"),
            0x14A1 => (Self::Vt, "雷柏 VT0 Air MAX"),
            0x3102 => (Self::Vt, "雷柏 VT3 Max Gen 2"),
            0x1215 => (Self::LegacyVt, "雷柏 VT3 Pro"),
            0x1233 => (Self::LegacyVt, "雷柏 VT1 Pro Max"),
            0x1244 => (Self::LegacyVt, "雷柏 VT3 Pro Max"),
            0x3103 => (Self::LegacyVt, "雷柏 VT9 Pro Mini"),
            0x1872 => (Self::Mt560, "雷柏 MT560"),
            _ => return None,
        })
    }

    fn accepts_collection(self, usage: u16, length: u16) -> bool {
        match self {
            Self::Vt => usage == 2 && matches!(length, 13 | 16 | 19),
            Self::LegacyVt => matches!(usage, 2 | 0x0E) && length == 7,
            Self::Mt560 => usage == 0x0E && (7..=64).contains(&length),
        }
    }

    fn report_id(self) -> u8 {
        match self {
            Self::Vt => 0x07,
            Self::LegacyVt | Self::Mt560 => 0xBB,
        }
    }

    fn decode(self, report: &[u8]) -> Option<(u8, Option<bool>)> {
        if report.first().copied() != Some(self.report_id()) {
            return None;
        }
        let (percent, charging) = match self {
            Self::Vt if matches!(report.len(), 13 | 16 | 19) && report[1] & 0x0f == 0 => {
                let charging = match report[7] {
                    1 => false,
                    2 | 3 => true,
                    _ => return None,
                };
                (report[8], Some(charging))
            }
            Self::LegacyVt if report.len() == 7 && report[1] == 0xB0 && report[4] == 3 => {
                let charging = match report[5] {
                    1 => false,
                    2 => true,
                    _ => return None,
                };
                (report[6], Some(charging))
            }
            Self::Mt560
                if (7..=64).contains(&report.len()) && report[1] == 0xB0 && report[5] == 1 =>
            {
                (report[6], None)
            }
            _ => return None,
        };
        (percent <= 100).then_some((percent, charging))
    }
}

fn split_pid<'a>(value: &'a str, prefix: &str) -> Option<(u16, &'a str)> {
    let rest = value.strip_prefix(prefix)?;
    Some((
        u16::from_str_radix(rest.get(..4)?, 16).ok()?,
        rest.get(4..)?,
    ))
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn report_length(handle: HANDLE, protocol: Protocol) -> Option<usize> {
    let mut data = PHIDP_PREPARSED_DATA::default();
    let mut caps = HIDP_CAPS::default();
    unsafe {
        if !HidD_GetPreparsedData(handle, &mut data).as_bool() {
            return None;
        }
        let status = HidP_GetCaps(data, &mut caps);
        let length = caps.InputReportByteLength;
        let supported = status == HIDP_STATUS_SUCCESS
            && caps.UsagePage == 0xff00
            && protocol.accepts_collection(caps.Usage, length)
            && has_input_report(data, &caps, protocol.report_id());
        let _ = HidD_FreePreparsedData(data);
        supported.then_some(usize::from(length))
    }
}

fn has_input_report(data: PHIDP_PREPARSED_DATA, caps: &HIDP_CAPS, report_id: u8) -> bool {
    let mut buttons = vec![HIDP_BUTTON_CAPS::default(); usize::from(caps.NumberInputButtonCaps)];
    if !buttons.is_empty() {
        let mut count = caps.NumberInputButtonCaps;
        let status =
            unsafe { HidP_GetButtonCaps(HidP_Input, buttons.as_mut_ptr(), &mut count, data) };
        if status == HIDP_STATUS_SUCCESS
            && buttons
                .iter()
                .take(usize::from(count))
                .any(|cap| cap.ReportID == report_id)
        {
            return true;
        }
    }
    let mut count = caps.NumberInputValueCaps;
    let mut values = vec![HIDP_VALUE_CAPS::default(); usize::from(count)];
    !values.is_empty()
        && unsafe { HidP_GetValueCaps(HidP_Input, values.as_mut_ptr(), &mut count, data) }
            == HIDP_STATUS_SUCCESS
        && values
            .iter()
            .take(usize::from(count))
            .any(|cap| cap.ReportID == report_id)
}

struct Reader {
    handle: Handle,
    _event: Handle,
    operation: Box<OVERLAPPED>,
    buffer: Box<[u8]>,
    protocol: Protocol,
    name: &'static str,
    pending: bool,
    latest: Option<BatteryReading>,
}
impl Reader {
    fn open(path: &[u16], protocol: Protocol, name: &'static str) -> Option<Self> {
        // Shared and read-only: never open a keyboard/mouse input collection for reading.
        let query = Handle(unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                HANDLE::default(),
            )
            .ok()?
        });
        let report_length = report_length(query.0, protocol)?;
        let handle = Handle(unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                HANDLE::default(),
            )
            .ok()?
        });
        let event = Handle(unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok()? });
        Some(Self {
            handle,
            operation: Box::new(OVERLAPPED {
                hEvent: event.0,
                ..Default::default()
            }),
            buffer: vec![0; report_length].into_boxed_slice(),
            protocol,
            name,
            _event: event,
            pending: false,
            latest: None,
        })
    }

    fn poll(&mut self) -> Result<()> {
        // Drain queued reports, keeping an overlapped read waiting for the next report.
        for _ in 0..8 {
            if !self.pending {
                let read = unsafe {
                    ReadFile(
                        self.handle.0,
                        Some(&mut self.buffer),
                        None,
                        Some(self.operation.as_mut()),
                    )
                };
                if let Err(error) = read {
                    if error.code() != ERROR_IO_PENDING.to_hresult() {
                        return Err(error);
                    }
                }
                self.pending = true;
            }
            let mut len = 0;
            match unsafe {
                GetOverlappedResult(self.handle.0, self.operation.as_ref(), &mut len, false)
            } {
                Err(error) if error.code() == ERROR_IO_INCOMPLETE.to_hresult() => break,
                result => {
                    self.pending = false;
                    result?;
                }
            }
            if let Some((percent, charging)) = self.buffer.get(..len as usize).and_then(|report| {
                (report.len() == self.buffer.len())
                    .then(|| self.protocol.decode(report))
                    .flatten()
            }) {
                self.latest = Some(BatteryReading::new(
                    percent,
                    BatterySource::RapooReceiver,
                    Instant::now(),
                    charging,
                ));
            }
        }
        Ok(())
    }
}
impl Drop for Reader {
    fn drop(&mut self) {
        if self.pending {
            // The read must finish before the kernel can no longer access the pinned allocations.
            unsafe {
                let _ = CancelIoEx(self.handle.0, Some(self.operation.as_ref()));
                let _ = GetOverlappedResult(self.handle.0, self.operation.as_ref(), &mut 0, true);
            }
        }
    }
}

struct Candidate {
    path: Vec<u16>,
    protocol: Protocol,
    name: &'static str,
}

fn paths(connected: &std::collections::BTreeSet<u16>) -> Option<BTreeMap<String, Candidate>> {
    let class = unsafe { HidD_GetHidGuid() };
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    for _ in 0..3 {
        let mut size = 0;
        if unsafe { CM_Get_Device_Interface_List_SizeW(&mut size, &class, PCWSTR::null(), flags) }
            != CR_SUCCESS
        {
            return None;
        }
        let mut buffer = vec![0; size as usize];
        match unsafe { CM_Get_Device_Interface_ListW(&class, PCWSTR::null(), &mut buffer, flags) } {
            CR_SUCCESS => {
                return Some(
                    buffer
                        .split(|&ch| ch == 0)
                        .take_while(|p| !p.is_empty())
                        .filter_map(|p| {
                            let path = String::from_utf16_lossy(p).to_ascii_uppercase();
                            let (pid, suffix) = split_pid(&path, HID_PREFIX)?;
                            if !connected.contains(&pid)
                                || !suffix.starts_with("&MI_01&") && !suffix.starts_with("&MI_01#")
                            {
                                return None;
                            }
                            let (protocol, name) = Protocol::identify(pid)?;
                            let mut wide = p.to_vec();
                            wide.push(0);
                            Some((
                                path,
                                Candidate {
                                    path: wide,
                                    protocol,
                                    name,
                                },
                            ))
                        })
                        .collect(),
                )
            }
            CR_BUFFER_SMALL => continue,
            _ => return None,
        }
    }
    None
}

#[derive(Default)]
pub(super) struct Monitor {
    readers: BTreeMap<String, Reader>,
}

impl Monitor {
    pub(super) fn append_devices(&mut self, usb: &[String], devices: &mut Vec<Device>) {
        let connected: std::collections::BTreeSet<_> = usb
            .iter()
            .filter_map(|id| {
                let id = id.to_ascii_uppercase();
                let (pid, suffix) = split_pid(&id, USB_PREFIX)?;
                (suffix.starts_with('\\') && Protocol::identify(pid).is_some()).then_some(pid)
            })
            .collect();
        if connected.is_empty() {
            self.readers.clear();
            return;
        }
        self.readers.retain(|path, _| {
            split_pid(path, HID_PREFIX).is_some_and(|(pid, _)| connected.contains(&pid))
        });
        if let Some(paths) = paths(&connected) {
            self.readers.retain(|path, _| paths.contains_key(path));
            for (path, candidate) in paths {
                if let std::collections::btree_map::Entry::Vacant(entry) = self.readers.entry(path)
                {
                    if let Some(reader) =
                        Reader::open(&candidate.path, candidate.protocol, candidate.name)
                    {
                        entry.insert(reader);
                    }
                }
            }
        }
        self.readers.retain(|_, reader| reader.poll().is_ok());
        devices.extend(self.readers.iter().map(|(path, reader)| Device {
            id: format!("rapoo:{path}"),
            name: reader.name.into(),
            kind: DeviceKind::Mouse,
            connected: true,
            battery: reader.latest.as_ref().map(|reading| reading.percent),
            reading: reader.latest.clone(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_only_valid_wireless_battery_reports() {
        let mut report = [
            0x07, 0x40, 4, 0x86, 10, 0x86, 10, 1, 84, 0, 6, 0x81, 0, 0x70, 0x46, 0x10, 0, 5, 0xb5,
        ];
        assert_eq!(Protocol::Vt.decode(&report), Some((84, Some(false))));
        report[7] = 2;
        assert_eq!(Protocol::Vt.decode(&report), Some((84, Some(true))));
        report[8] = 0;
        assert_eq!(Protocol::Vt.decode(&report), Some((0, Some(true))));
        report[8] = 127;
        assert_eq!(Protocol::Vt.decode(&report), None);
        report[8] = 84;
        report[1] = 0x42;
        assert_eq!(Protocol::Vt.decode(&report), None);
        report[1] = 0x40;
        report[7] = 0;
        assert_eq!(Protocol::Vt.decode(&report), None);
        assert_eq!(Protocol::Vt.decode(&report[..18]), None);
    }

    #[test]
    fn checks_report_layout_and_receiver_family() {
        assert!(Protocol::identify(0x9999).is_none());
        assert!(Protocol::Vt.accepts_collection(2, 13));
        assert!(Protocol::Vt.accepts_collection(2, 16));
        assert!(!Protocol::Vt.accepts_collection(0x0E, 19));
        let legacy = [0xBB, 0xB0, 0x71, 0x84, 3, 1, 100];
        assert_eq!(Protocol::LegacyVt.decode(&legacy), Some((100, Some(false))));
        assert_eq!(Protocol::Mt560.decode(&legacy), Some((100, None)));
        assert_eq!(Protocol::Vt.decode(&legacy), None);
        let mut legacy = legacy;
        legacy[4] = 2;
        assert_eq!(Protocol::LegacyVt.decode(&legacy), None);
        let mut modern = [0; 16];
        modern[0] = 7;
        modern[7] = 3;
        modern[8] = 82;
        assert_eq!(Protocol::Vt.decode(&modern), Some((82, Some(true))));
        assert_eq!(Protocol::Vt.decode(&modern[..13]), Some((82, Some(true))));
    }

    #[test]
    #[ignore = "requires a connected 24AE:1470 Rapoo mouse and its 2.4 GHz receiver"]
    fn reads_live_rapoo_battery() {
        let service = super::super::spawn_receivers(Default::default(), || {});
        let deadline = Instant::now() + std::time::Duration::from_secs(16);
        while let Ok(devices) = service
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if let Some(device) = devices.iter().find(|d| {
                d.reading
                    .as_ref()
                    .is_some_and(|r| r.source == BatterySource::RapooReceiver)
            }) {
                let reading = device.reading.as_ref().unwrap();
                assert_eq!(device.battery, Some(reading.percent));
                assert_eq!(device.kind, DeviceKind::Mouse);
                println!(
                    "{}: {}% (charging={:?})",
                    device.name, reading.percent, reading.charging
                );
                return;
            }
        }
        panic!("no live Rapoo battery reading");
    }
}
