//! One device session over an already-open transport: the path the GUI drives.
//!
//! The CLI spells its write sequence out in `m241-cli/src/fw.rs` because each
//! step there has its own console output, retry policy and `--json` document.
//! The GUI needs the same sequence with progress reporting and no console, so
//! the sequence lives here once and the GUI calls it. Both paths still reach
//! flash through [`DownloadAgent`]: this module adds no write of its own, and
//! every acceptance rule (`check_layout`, `check_image`, `verify_device`,
//! `verify_unit_markers`) is the one in [`crate::da`].
//!
//! The functions take the transport by value and consume it. A session is one
//! conversation with the unit; handing the same port to two sessions is the
//! mistake this shape makes impossible.
//!
//! # What this module does not do
//!
//! It does not open a port, resolve a path, read a file or build a
//! [`Confirmation`]. A caller that has none of those has not reached the write
//! step yet. In particular, a typed `WRITE` remains the GUI's own
//! acknowledgement: [`Confirmation::granted`] is constructed by the screen after
//! the user typed the word, and [`FlashRequest::confirmation`] is the only
//! confirmation this module accepts.

use std::time::Duration;

use m241_core::protocol::brom::{BASE_ADDR_FIRMWARE, DEFAULT_BOOTROM_BAUD, DUMP_CHUNK, MtkBootRom};
use m241_core::protocol::pmtk::{
    BT_MAC_LEN, DEFAULT_REPLY_TIMEOUT, DEFAULT_STREAM_WINDOW, EntryTiming, NMEA_BAUD, PmtkClient,
    StreamState, UNSET_BT_MAC, format_bt_mac,
};
use m241_core::protocol::port::Transport;
use m241_core::{Error, Result};

use crate::da::{
    Confirmation, DaDigest, DaLoadId, DaLoader, DownloadAgent, FLASH_WRITE_LENGTH,
    FLASH_WRITE_START, PROBE_ADDRESSES, PendingWrite, ReadBackPolicy, TransplantedVendorImage,
    UnverifiedImage, VECTOR, VendorImage, WriteReport, brom_restart as da_brom_restart,
    check_da_image_against, read_bt_mac_from_image, read_candidates,
};

/// Bytes a GUI dump reads: the shipped firmware range.
///
/// The same constant the write uses, not a second number: a dump taken for the
/// backup §2.3 requires must be the span `verify_device` will compare.
pub const FIRMWARE_DUMP_LENGTH: usize = FLASH_WRITE_LENGTH;

/// How long the unit is given to boot its firmware after `0xD9` before the
/// BootROM re-entry probe.
///
/// **Intended** to be the CLI's value (`BOOTROM_REENTRY_SETTLE`), but the two are
/// independent literals: this one and `m241-cli/src/fw.rs`'s must be kept equal
/// by hand, and a change to one does not change the other. A shared constant
/// would be better; until then, "the same value" is a convention, not a fact the
/// compiler enforces.
///
/// ⚠️ 未検証 for this combination: the CLI's write route has run on hardware
/// (docs/dev/05-verification.md), but a GUI-driven write and read-back have not.
pub const REENTRY_SETTLE: Duration = Duration::from_millis(250);

/// Where a session has got to, for a progress line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Opening the BootROM: the NMEA probe and `$PMTK180`, or `--assume-brom`.
    Entering,
    /// Reading the firmware range through the BootROM.
    Reading,
    /// Comparing the unit with the backup before any erase.
    Comparing,
    /// Writing the DA into the chip's RAM.
    LoadingDa,
    /// Programming the range (`0xD3` + `0xD5`).
    Writing,
    /// Restarting with `0xD9` and reading the range back.
    ReadingBack,
}

/// How a `--allow-vendor` flash protected (or attempted to protect) the unit's Bluetooth MAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacProtectionMethod {
    /// Not a vendor write; the unit's own backup/image already holds its MAC.
    NotApplicable,
    /// Primary route: saved via `$PMTK492`, flashed unmodified vendor payload, soft-restarted,
    /// and restored via `$PMTK392`.
    PmtkRestored { mac: [u8; BT_MAC_LEN] },
    /// Fallback route: `--assume-brom` or `$PMTK492` unavailable; transplanted `0xF8..0xFD`
    /// from `--backup` after pinned SHA-256 verification.
    TransplantedFromBackup { mac: [u8; BT_MAC_LEN] },
    /// Primary route flashed and verified the unmodified vendor payload, but `$PMTK392`
    /// restore (or trailing soft restart) failed; carries the saved MAC for manual recovery.
    PmtkRestoreFailed { mac: [u8; BT_MAC_LEN] },
}

/// Timings for the PMTK/BootROM exchanges inside [`flash_with_timings`].
#[derive(Debug, Clone, Copy)]
pub struct PmtkTimings {
    pub reply_timeout: Duration,
    pub stream_window: Duration,
    pub entry_timing: EntryTiming,
    pub reentry_settle: Duration,
}

impl PmtkTimings {
    /// Production timings calibrated against real hardware.
    #[must_use]
    pub fn real() -> Self {
        Self {
            reply_timeout: DEFAULT_REPLY_TIMEOUT,
            stream_window: DEFAULT_STREAM_WINDOW,
            entry_timing: EntryTiming::real(),
            reentry_settle: REENTRY_SETTLE,
        }
    }

    /// Shortened timings for simulator tests.
    #[cfg(test)]
    #[must_use]
    pub fn fast() -> Self {
        Self {
            reply_timeout: Duration::from_millis(50),
            stream_window: Duration::from_millis(5),
            entry_timing: EntryTiming::fast(),
            reentry_settle: Duration::from_millis(1),
        }
    }
}

impl Default for PmtkTimings {
    fn default() -> Self {
        Self::real()
    }
}

/// Resolved Bluetooth MAC protection strategy prior to erasing/programming flash.
#[derive(Debug)]
pub enum VendorMacResolution {
    /// Primary NMEA route: live MAC was saved before entering BootROM.
    PmtkSaved { mac: [u8; BT_MAC_LEN] },
    /// Fallback route: `--backup`'s `0xF8..0xFD` was transplanted after pinned SHA-256 verification.
    BackupTransplanted {
        transplanted: TransplantedVendorImage,
    },
}

/// What a running session reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A stage began.
    Stage(Stage),
    /// Bytes read by a dump.
    Dump { read: usize, total: usize },
    /// The DA answered and named itself.
    DaLoaded { version: u16, region: u8 },
    /// Packets acknowledged by the DA, and the bytes they cover.
    Write {
        packets: usize,
        bytes: usize,
        total: usize,
    },
    /// Non-fatal safety/operational warning emitted during the flow.
    Warning(String),
    /// Bluetooth MAC protection outcome for `--allow-vendor` writes.
    MacProtection(MacProtectionMethod),
}

/// Put an open transport where a BootROM read works.
///
/// `assume_brom` is the caller's choice, the GUI's `--assume-brom` equivalent:
/// the port is opened at 115200 and the four-probe sync is tried directly.
/// Otherwise the safe route runs: probe NMEA once, and only a streaming
/// firmware is handed over with `$PMTK180`; definitive silence is treated as
/// "already in the BootROM", and an unclear line is a refusal. Nothing here
/// asserts DTR/RTS.
fn enter_bootrom<T: Transport>(mut transport: T, assume_brom: bool) -> Result<T> {
    if assume_brom {
        transport.set_baud(DEFAULT_BOOTROM_BAUD)?;
        return Ok(transport);
    }
    let mut client = PmtkClient::new(transport)
        .with_reply_timeout(DEFAULT_REPLY_TIMEOUT)
        .with_stream_window(DEFAULT_STREAM_WINDOW)
        .with_entry_timing(EntryTiming::real());
    match client.probe_stream()? {
        StreamState::Streaming => {
            client.enter_bootrom_after(StreamState::Streaming)?;
            Ok(client.into_transport())
        }
        StreamState::Silent => {
            let mut transport = client.into_transport();
            transport.set_baud(DEFAULT_BOOTROM_BAUD)?;
            Ok(transport)
        }
        StreamState::Unknown => Err(Error::Safety {
            reason: String::from(
                "bytes arrived but no complete NMEA sentence did, so the line state is not \
                 usable; reconnect the cable and retry, or select the already-in-BootROM route",
            ),
        }),
    }
}

/// Read `length` bytes from [`BASE_ADDR_FIRMWARE`] in [`DUMP_CHUNK`] frames.
fn read_flash<T: Transport>(
    rom: &mut MtkBootRom<T>,
    length: usize,
    on_event: &mut dyn FnMut(Event),
) -> Result<Vec<u8>> {
    let mut image: Vec<u8> = Vec::with_capacity(length);
    while image.len() < length {
        let want = DUMP_CHUNK.min(length - image.len());
        let offset = u32::try_from(image.len()).map_err(|_| {
            Error::State(format!(
                "dump offset {} does not fit the 32-bit BootROM address space",
                image.len()
            ))
        })?;
        let address = BASE_ADDR_FIRMWARE.checked_add(offset).ok_or_else(|| {
            Error::State(format!(
                "BootROM read of {length} bytes runs past the 32-bit address space"
            ))
        })?;
        let chunk = rom.read16(address, want)?;
        image.extend_from_slice(&chunk);
        on_event(Event::Dump {
            read: image.len(),
            total: length,
        });
    }
    Ok(image)
}

/// Enter the BootROM and sync, without reading anything.
///
/// The screen's "is the unit in the BootROM now?" action: it answers whether the
/// four-probe sync works over the chosen entry route, which is what a person
/// needs after a failed write. It sends no DA command and touches no flash.
///
/// # Errors
///
/// The entry refusal, or a sync timeout.
pub fn probe_bootrom<T: Transport>(transport: T, assume_brom: bool) -> Result<()> {
    let transport = enter_bootrom(transport, assume_brom)?;
    let mut rom = MtkBootRom::new(transport);
    rom.sync()
}

/// Enter the BootROM (or connect directly with `assume_brom`), sync, and soft-restart
/// the chip back into firmware via `0xA1` WRITE16 (`FUN_00101920`).
///
/// Never asserts DTR/RTS and touches no flash.
///
/// # Errors
///
/// BootROM entry refusal, sync timeout, or `0xA1` echo/transport failure.
pub fn brom_restart<T: Transport>(transport: T, assume_brom: bool) -> Result<()> {
    let transport = enter_bootrom(transport, assume_brom)?;
    let mut rom = MtkBootRom::new(transport);
    rom.sync()?;
    da_brom_restart(&mut rom)
}

/// Send the Download Agent's one-byte `0xD9` restart command at BootROM baud.
///
/// Used when a previous session left the DA running in RAM; sends no reply-bearing
/// frames and writes no flash.
///
/// # Errors
///
/// [`Error::Io`] if baud setting or writing `0xD9` fails.
pub fn da_restart<T: Transport>(mut transport: T) -> Result<()> {
    transport.set_baud(DEFAULT_BOOTROM_BAUD)?;
    let mut da = DownloadAgent::new(transport);
    da.restart()
}

/// Enter BootROM while resolving Bluetooth MAC protection for a `--allow-vendor` write.
///
/// - When `!assume_brom` and NMEA is streaming, queries `$PMTK492*3D` -> `$PMTK592` first.
///   On success, enters BootROM and returns [`VendorMacResolution::PmtkSaved`] so the
///   unmodified vendor payload can be flashed and the MAC restored afterward with `$PMTK392`.
/// - When `assume_brom`, already in BootROM (`Silent`), or `$PMTK492` fails, falls back
///   to transplanting `backup`'s `0xF8..0xFD` MAC into the SHA-256-verified vendor payload.
/// - Emits prominent warnings via `on_warning` when the obtained or backup MAC is
///   `FF:FF:FF:FF:FF:FF` or when entering a path that cannot protect a non-FF MAC.
///
/// # Errors
///
/// Entry refusal (`StreamState::Unknown`), transport error, or invalid backup shape.
pub fn enter_bootrom_for_vendor<T: Transport>(
    mut transport: T,
    assume_brom: bool,
    backup: &[u8],
    vendor: VendorImage<'_>,
    timings: PmtkTimings,
    on_warning: &mut dyn FnMut(&str),
) -> Result<(T, VendorMacResolution)> {
    let backup_mac = read_bt_mac_from_image(backup);
    if backup_mac == Some(UNSET_BT_MAC) {
        on_warning(
            "warning: バックアップ内の Bluetooth MAC (0xF8..0xFD) が FF:FF:FF:FF:FF:FF です。",
        );
    }

    if assume_brom {
        on_warning(
            "warning: --assume-brom 指定のため NMEA $PMTK492 退避はスキップされ、公式 SHA-256 \
             検証後にバックアップの 0xF8..0xFD を移植します（フォールバック経路）。",
        );
        if backup_mac == Some(UNSET_BT_MAC) {
            on_warning(
                "warning: 非 FF の Bluetooth MAC を保護できない経路に入りました。バックアップ内 \
                 MAC も FF:FF:FF:FF:FF:FF のため、本体の Bluetooth MAC が未設定値で上書きされます。",
            );
        }
        let transplanted = vendor.transplant_mac_from_backup(backup)?;
        transport.set_baud(DEFAULT_BOOTROM_BAUD)?;
        return Ok((
            transport,
            VendorMacResolution::BackupTransplanted { transplanted },
        ));
    }

    let mut client = PmtkClient::new(transport)
        .with_reply_timeout(timings.reply_timeout)
        .with_stream_window(timings.stream_window)
        .with_entry_timing(timings.entry_timing);

    match client.probe_stream()? {
        StreamState::Streaming => match client.query_bt_mac() {
            Ok(live_mac) => {
                if live_mac == UNSET_BT_MAC {
                    on_warning(
                        "warning: 実機から $PMTK492 で取得した Bluetooth MAC が \
                         FF:FF:FF:FF:FF:FF です（未設定または消去済み）。",
                    );
                }
                client.enter_bootrom_after(StreamState::Streaming)?;
                Ok((
                    client.into_transport(),
                    VendorMacResolution::PmtkSaved { mac: live_mac },
                ))
            }
            Err(err) => {
                on_warning(&format!(
                    "warning: NMEA $PMTK492 で Bluetooth MAC を退避できなかったため（{err}）、\
                     公式 SHA-256 検証後にバックアップの 0xF8..0xFD を移植するフォールバック経路へ切り替えます。"
                ));
                if backup_mac == Some(UNSET_BT_MAC) {
                    on_warning(
                        "warning: 非 FF の Bluetooth MAC を保護できない経路に入りました。バックアップ内 \
                         MAC も FF:FF:FF:FF:FF:FF のため、本体の Bluetooth MAC が未設定値で上書きされます。",
                    );
                }
                let transplanted = vendor.transplant_mac_from_backup(backup)?;
                client.enter_bootrom_after(StreamState::Streaming)?;
                Ok((
                    client.into_transport(),
                    VendorMacResolution::BackupTransplanted { transplanted },
                ))
            }
        },
        StreamState::Silent => {
            on_warning(
                "warning: 端末がすでに BootROM 待機中のため NMEA $PMTK492 は使用できず、公式 \
                 SHA-256 検証後にバックアップの 0xF8..0xFD を移植します（フォールバック経路）。",
            );
            if backup_mac == Some(UNSET_BT_MAC) {
                on_warning(
                    "warning: 非 FF の Bluetooth MAC を保護できない経路に入りました。バックアップ内 \
                     MAC も FF:FF:FF:FF:FF:FF のため、本体の Bluetooth MAC が未設定値で上書きされます。",
                );
            }
            let transplanted = vendor.transplant_mac_from_backup(backup)?;
            let mut transport = client.into_transport();
            transport.set_baud(DEFAULT_BOOTROM_BAUD)?;
            Ok((
                transport,
                VendorMacResolution::BackupTransplanted { transplanted },
            ))
        }
        StreamState::Unknown => Err(Error::Safety {
            reason: String::from(
                "bytes arrived but no complete NMEA sentence did, so the line state is not \
                 usable; reconnect the cable and retry, or select the already-in-BootROM route",
            ),
        }),
    }
}

/// Restore a saved Bluetooth MAC via `$PMTK392` after BootROM `0xA1` soft restart.
///
/// Best-effort: flash write and verification have already completed, so a failure here
/// emits a warning carrying the saved MAC and returns [`MacProtectionMethod::PmtkRestoreFailed`].
pub fn restore_bt_mac_after_restart<T: Transport>(
    mut transport: T,
    mac: [u8; BT_MAC_LEN],
    timings: PmtkTimings,
    on_warning: &mut dyn FnMut(&str),
) -> MacProtectionMethod {
    std::thread::sleep(timings.reentry_settle);
    let result = (|| -> Result<()> {
        transport.set_baud(NMEA_BAUD)?;
        transport.clear_input()?;
        let mut client = PmtkClient::new(transport)
            .with_reply_timeout(timings.reply_timeout)
            .with_stream_window(timings.stream_window)
            .with_entry_timing(timings.entry_timing);
        match client.probe_stream()? {
            StreamState::Streaming => client.set_bt_mac(mac),
            StreamState::Silent | StreamState::Unknown => Err(Error::State(String::from(
                "firmware did not stream NMEA after BootROM soft restart for $PMTK392 restore",
            ))),
        }
    })();
    match result {
        Ok(()) => MacProtectionMethod::PmtkRestored { mac },
        Err(err) => {
            on_warning(&format!(
                "warning: フラッシュ書き込みと読み戻し照合は成功しましたが、再起動後の $PMTK392 \
                 による Bluetooth MAC 復元に失敗しました（退避済み MAC: {}、詳細: {err}）。",
                format_bt_mac(mac)
            ));
            MacProtectionMethod::PmtkRestoreFailed { mac }
        }
    }
}

/// Read the firmware range off the unit. Read-only: no erase, no program.
///
/// # Errors
///
/// The BootROM entry refusal, a sync timeout, or a framing error from a read.
pub fn dump<T: Transport>(
    transport: T,
    assume_brom: bool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Vec<u8>> {
    on_event(Event::Stage(Stage::Entering));
    let transport = enter_bootrom(transport, assume_brom)?;
    on_event(Event::Stage(Stage::Reading));
    let mut rom = MtkBootRom::new(transport);
    rom.sync()?;
    read_flash(&mut rom, FIRMWARE_DUMP_LENGTH, on_event)
}

/// Everything one write needs, after the caller has read every file.
#[derive(Debug)]
pub struct FlashRequest<'a> {
    /// The user's own dump: the unit is compared with it, and the strict
    /// acceptance rule diffs the image against it.
    pub backup: &'a [u8],
    /// The image to write on the strict path.
    pub image: &'a [u8],
    /// The pinned vendor DA, checked here before a byte goes out.
    pub da: &'a [u8],
    /// The digest the DA file must have. Production callers pass
    /// [`DaDigest::vendor`]; tests use the simulator feature's token so the
    /// whole write path can run against a fake DA without the vendor binary.
    pub da_digest: DaDigest,
    /// The typed acknowledgement the user gave.
    pub confirmation: Confirmation,
    /// `--recover`: write the backup itself and skip the whole-unit compare,
    /// keeping the vector and family markers.
    pub recover: bool,
    /// Take the `--assume-brom` entry route.
    pub assume_brom: bool,
    /// The vendor token when `--allow-vendor` applies.
    pub vendor: Option<VendorImage<'a>>,
    /// The unverified token when `--allow-unverified` applies.
    pub unverified: Option<UnverifiedImage<'a>>,
}

/// Check the DA without opening a port, so a bad file is refused first.
///
/// # Errors
///
/// [`Error::Safety`] when the file is not the pinned vendor DA.
pub fn check_da(da: &[u8]) -> Result<()> {
    check_da_image_against(da, DaDigest::vendor())
}

/// The image this request writes, for the read-back comparison.
fn written_image<'a>(request: &FlashRequest<'a>) -> &'a [u8] {
    if let Some(vendor) = request.vendor {
        vendor.image()
    } else if let Some(unverified) = &request.unverified {
        unverified.image()
    } else if request.recover {
        request.backup
    } else {
        request.image
    }
}

/// One `0xD3` + `0xD5` attempt on the strict, recovery, vendor or unverified
/// path.
///
/// Every arm reports progress: a recovery write is the moment the user most needs
/// to see that packets are moving, and a bar that stays at 0 % because the sink
/// was only wired to the strict arm is a display that lies about the state.
fn write_once<T: Transport>(
    da: &mut DownloadAgent<T>,
    request: &FlashRequest<'_>,
    on_event: &mut dyn FnMut(Event),
) -> Result<PendingWrite> {
    let total = written_image(request).len();
    let mut progress = |packets: usize, bytes: usize| {
        on_event(Event::Write {
            packets,
            bytes,
            total,
        });
    };
    if let Some(vendor) = request.vendor {
        da.write_vendor_with_progress(request.confirmation, request.backup, vendor, &mut progress)
    } else if let Some(unverified) = &request.unverified {
        da.write_unverified_with_progress(request.confirmation, unverified, &mut progress)
    } else if request.recover {
        da.write_with_progress(
            request.confirmation,
            request.backup,
            request.backup,
            &mut progress,
        )
    } else {
        da.write_with_progress(
            request.confirmation,
            request.backup,
            request.image,
            &mut progress,
        )
    }
}

/// Restart with `0xD9`, then re-enter the BootROM over NMEA and `$PMTK180`.
///
/// This is the CLI's read-back route, including the settle and the one-probe
/// hand-over. It never asserts DTR/RTS.
fn reenter_for_read_back_with_timings<T: Transport>(
    mut transport: T,
    timings: PmtkTimings,
) -> Result<T> {
    std::thread::sleep(timings.reentry_settle);
    transport.set_baud(NMEA_BAUD)?;
    // The DA conversation leaves bytes queued; a stale byte must not be read as
    // the restarted firmware's stream.
    transport.clear_input()?;
    let mut client = PmtkClient::new(transport)
        .with_reply_timeout(timings.reply_timeout)
        .with_stream_window(timings.stream_window)
        .with_entry_timing(timings.entry_timing);
    match client.probe_stream()? {
        StreamState::Streaming => {
            client.enter_bootrom_after(StreamState::Streaming)?;
            Ok(client.into_transport())
        }
        StreamState::Silent | StreamState::Unknown => Err(Error::State(String::from(
            "the unit did not stream NMEA after the restart, so the BootROM could not be \
             re-entered and the read-back was not performed. The write itself finished; do not \
             assume it failed. Use the GUI's restart and BootROM re-entry actions, then read the \
             unit with the dump step to see what it holds",
        ))),
    }
}

fn write_once_resolved<T: Transport>(
    da: &mut DownloadAgent<T>,
    request: &FlashRequest<'_>,
    transplanted: Option<&TransplantedVendorImage>,
    on_event: &mut dyn FnMut(Event),
) -> Result<PendingWrite> {
    if let Some(transplanted) = transplanted {
        let total = transplanted.image().len();
        let mut progress = |packets: usize, bytes: usize| {
            on_event(Event::Write {
                packets,
                bytes,
                total,
            });
        };
        return da.write_vendor_with_mac_transplant_with_progress(
            request.confirmation,
            request.backup,
            transplanted,
            &mut progress,
        );
    }
    write_once(da, request, on_event)
}

/// Append a restart note to an error, keeping its variant where one exists.
fn with_note(err: Error, note: &str) -> Error {
    match err {
        Error::Framing { what, offset } => Error::Framing {
            what: format!("{what}. {note}"),
            offset,
        },
        Error::Timeout { what, timeout } => Error::Timeout {
            what: format!("{what}. {note}"),
            timeout,
        },
        Error::Rejected { what } => Error::Rejected {
            what: format!("{what}. {note}"),
        },
        Error::Safety { reason } => Error::Safety {
            reason: format!("{reason}. {note}"),
        },
        other => Error::State(format!("{other}. {note}")),
    }
}

/// Write the range and read it back. The only GUI write route.
///
/// The sequence is the CLI's: DA digest check, BootROM entry, sync, whole-unit
/// comparison against the backup (or the markers in recovery), DA load, write,
/// `0xD9`, re-entry, read-back comparison. On a write error the unit is
/// restarted with `0xD9` (best effort) and the error says so; this module does
/// **not** retry on its own, and recovery is an explicit second call with
/// [`FlashRequest::recover`].
///
/// # Errors
///
/// [`Error::Safety`] before a port byte is written for a bad DA, a confirmation
/// token that was never granted, a unit that does not hold the backup, or an
/// image outside the backup diff. Once `0xD3` has gone out, the DA's errors
/// carry [`crate::da::PartialWrite::recovery`].
pub fn flash<T: Transport>(
    transport: T,
    request: &FlashRequest<'_>,
    on_event: &mut dyn FnMut(Event),
) -> Result<WriteReport> {
    flash_with_timings(transport, request, PmtkTimings::real(), on_event)
}

/// [`flash`] with caller-supplied [`PmtkTimings`] (used by simulator tests).
///
/// # Errors
///
/// As [`flash`].
pub fn flash_with_timings<T: Transport>(
    transport: T,
    request: &FlashRequest<'_>,
    timings: PmtkTimings,
    on_event: &mut dyn FnMut(Event),
) -> Result<WriteReport> {
    check_da_image_against(request.da, request.da_digest.clone())?;
    on_event(Event::Stage(Stage::Entering));
    let (transport, vendor_mac) = if let Some(vendor) = request.vendor {
        let mut warnings = Vec::new();
        let (transport, resolution) = enter_bootrom_for_vendor(
            transport,
            request.assume_brom,
            request.backup,
            vendor,
            timings,
            &mut |msg| warnings.push(msg.to_owned()),
        )?;
        for warning in warnings {
            on_event(Event::Warning(warning));
        }
        (transport, Some(resolution))
    } else {
        (enter_bootrom(transport, request.assume_brom)?, None)
    };
    let mut rom = MtkBootRom::new(transport);
    rom.sync()?;
    on_event(Event::Stage(Stage::Comparing));
    if request.recover {
        DownloadAgent::verify_unit_markers(&mut rom)?;
    } else {
        DownloadAgent::verify_device(&mut rom, request.backup)?;
    }
    on_event(Event::Stage(Stage::LoadingDa));
    let mut loader = DaLoader::new(rom.transport_mut());
    let id = loader.load_against(request.confirmation, request.da, request.da_digest.clone())?;
    on_event(Event::DaLoaded {
        version: id.version,
        region: id.region,
    });
    on_event(Event::Stage(Stage::Writing));
    let mut da = DownloadAgent::new(rom.into_transport());
    let transplanted_ref = match &vendor_mac {
        Some(VendorMacResolution::BackupTransplanted { transplanted }) => Some(transplanted),
        _ => None,
    };
    let pending = match write_once_resolved(&mut da, request, transplanted_ref, on_event) {
        Ok(pending) => pending,
        Err(err) => {
            let restart = da.restart();
            let note = match restart {
                Ok(()) => String::from(
                    "0xD9 was sent to restart the unit; it has no reply, so the restart cannot \
                     be confirmed. Nothing here is retried automatically",
                ),
                Err(restart_err) => format!(
                    "the automatic 0xD9 restart failed ({restart_err}); the DA may still be \
                     running in RAM. Use the GUI's restart or the already-in-BootROM route"
                ),
            };
            return Err(with_note(err, &note));
        }
    };
    on_event(Event::Stage(Stage::ReadingBack));
    let policy = if request.vendor.is_some() || request.unverified.is_some() {
        ReadBackPolicy::AllowPerUnitRestore
    } else {
        ReadBackPolicy::Strict
    };
    let expected_written = match transplanted_ref {
        Some(transplanted) => transplanted.image(),
        None => written_image(request),
    };
    let (report, transport) = pending.verify_written_with_policy_returning_transport(
        da,
        expected_written,
        FLASH_WRITE_START,
        |transport| reenter_for_read_back_with_timings(transport, timings),
        policy,
    )?;

    match vendor_mac {
        Some(VendorMacResolution::PmtkSaved { mac }) => {
            if report.restarted {
                let mut warnings = Vec::new();
                let method = restore_bt_mac_after_restart(transport, mac, timings, &mut |msg| {
                    warnings.push(msg.to_owned())
                });
                for warning in warnings {
                    on_event(Event::Warning(warning));
                }
                on_event(Event::MacProtection(method));
            } else {
                on_event(Event::Warning(format!(
                    "warning: フラッシュ書込・照合は成功しましたが BootROM 0xA1 ソフト再起動に失敗したため、\
                     退避済み Bluetooth MAC ({}) の $PMTK392 復元を実行できませんでした。",
                    format_bt_mac(mac)
                )));
                on_event(Event::MacProtection(
                    MacProtectionMethod::PmtkRestoreFailed { mac },
                ));
            }
        }
        Some(VendorMacResolution::BackupTransplanted { transplanted }) => {
            on_event(Event::MacProtection(
                MacProtectionMethod::TransplantedFromBackup {
                    mac: transplanted.mac(),
                },
            ));
        }
        None => {
            on_event(Event::MacProtection(MacProtectionMethod::NotApplicable));
        }
    }

    Ok(report)
}

/// One `0xD6` page at each candidate address, as the GUI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbePage {
    /// The address asked for.
    pub address: u32,
    /// The first four bytes, when the page was read.
    pub first_bytes: Option<[u8; 4]>,
    /// Whether those bytes are the M-241 vector.
    pub matches_vector: bool,
    /// Why the page could not be read, when it could not.
    pub error: Option<String>,
}

/// What `fw probe-da` found, without the console document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeDaReport {
    /// The DA the chip answered with.
    pub id: DaLoadId,
    /// One entry per candidate address, in [`PROBE_ADDRESSES`] order.
    pub pages: [ProbePage; PROBE_ADDRESSES.len()],
    /// The address that holds the image, when exactly one matched.
    pub settled: Option<u32>,
}

/// The single address a probe settles on, or `None` when 0 or 2+ pages matched.
///
/// Pulled out of [`probe_da`] so the rule — exactly one match settles the range,
/// none or several do not — is testable without a transport. A probe that matched
/// two pages must not pick one: the whole point of the probe is that the evidence
/// is ambiguous.
fn settled_address(matches: &[u32]) -> Option<u32> {
    match matches {
        [only] => Some(*only),
        _ => None,
    }
}

/// Load the DA into RAM and read both candidate addresses. Writes no flash.
///
/// `confirmation` is the GUI's typed `PROBE` acknowledgement, constructed by the
/// screen; the DA loader refuses an ungranted token before writing RAM.
/// `da_digest` is the file's digest token, as in [`flash`]: production callers
/// pass [`DaDigest::vendor`], and the simulator feature's token makes the probe
/// path testable against a fake DA.
///
/// # Errors
///
/// [`Error::Safety`] for a bad DA or an ungranted confirmation, then the BootROM
/// entry, sync and load errors. `0xD3` / `0xD4` / `0xD5` / `0xD9` are never sent.
pub fn probe_da<T: Transport>(
    transport: T,
    da: &[u8],
    da_digest: DaDigest,
    confirmation: Confirmation,
    assume_brom: bool,
    on_event: &mut dyn FnMut(Event),
) -> Result<ProbeDaReport> {
    check_da_image_against(da, da_digest.clone())?;
    on_event(Event::Stage(Stage::Entering));
    let transport = enter_bootrom(transport, assume_brom)?;
    let mut rom = MtkBootRom::new(transport);
    rom.sync()?;
    on_event(Event::Stage(Stage::LoadingDa));
    let mut loader = DaLoader::new(rom.transport_mut());
    let id = loader.load_against(confirmation, da, da_digest)?;
    on_event(Event::DaLoaded {
        version: id.version,
        region: id.region,
    });
    let mut da_session = DownloadAgent::new(rom.into_transport());
    let results = read_candidates(&mut da_session);
    let mut pages = Vec::with_capacity(PROBE_ADDRESSES.len());
    for (address, result) in PROBE_ADDRESSES.into_iter().zip(results) {
        pages.push(match result {
            Ok(page) => {
                let first: [u8; 4] = page.get(..VECTOR.len()).map_or([0; 4], |head| {
                    let mut bytes = [0u8; 4];
                    bytes.copy_from_slice(head);
                    bytes
                });
                ProbePage {
                    address,
                    first_bytes: Some(first),
                    matches_vector: first == VECTOR,
                    error: None,
                }
            }
            Err(err) => ProbePage {
                address,
                first_bytes: None,
                matches_vector: false,
                error: Some(err.to_string()),
            },
        });
    }
    let matches: Vec<u32> = pages
        .iter()
        .filter(|page| page.matches_vector)
        .map(|page| page.address)
        .collect();
    let settled = settled_address(&matches);
    let pages: [ProbePage; PROBE_ADDRESSES.len()] = pages.try_into().map_err(|_| {
        Error::State(String::from(
            "the DA probe returned a different number of pages than addresses",
        ))
    })?;
    Ok(ProbeDaReport { id, pages, settled })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::da::{DA_IMAGE_HEAD, DA_IMAGE_SIZE, PACKET_SIZE};
    use crate::simulator::FakeDa;

    /// A synthetic stock V1.13 image: the header fields the identifier reads,
    /// the stock epoch constants and the release marker. Everything else is
    /// erased flash, which is enough for the real planner, the real acceptance
    /// rule and the real device comparison.
    fn stock_image() -> Vec<u8> {
        use m241_core::firmware::PROFILE_V1_13;
        use m241_core::firmware::image::{
            BUILD_NUMBER_OFFSET, DEVICE_TYPE_OFFSET, EPOCH_CONSTANT_OFFSETS, FAMILY, FAMILY_OFFSET,
            FW_SIZE_OFFSET, GPS_EPOCH_UNIX,
        };
        let profile = PROFILE_V1_13;
        let mut data = vec![0xFF_u8; profile.size];
        data[..VECTOR.len()].copy_from_slice(&VECTOR);
        // Header fields are C strings: the bytes after them are NUL, not 0xFF.
        use m241_core::firmware::image::FAMILY_SIZE;
        data[FAMILY_OFFSET..FAMILY_OFFSET + FAMILY_SIZE].fill(0);
        data[FAMILY_OFFSET..FAMILY_OFFSET + FAMILY.len()].copy_from_slice(FAMILY.as_bytes());
        data[DEVICE_TYPE_OFFSET..].fill(0);
        let device = profile.device_type.as_bytes();
        data[DEVICE_TYPE_OFFSET..DEVICE_TYPE_OFFSET + device.len()].copy_from_slice(device);
        let marker = profile.name.as_bytes();
        data[profile.version_marker..profile.version_marker + marker.len()].copy_from_slice(marker);
        let stock = GPS_EPOCH_UNIX.to_le_bytes();
        for offset in EPOCH_CONSTANT_OFFSETS {
            data[offset..offset + stock.len()].copy_from_slice(&stock);
        }
        let declared = u32::try_from(profile.size).unwrap_or(0).to_le_bytes();
        data[FW_SIZE_OFFSET..FW_SIZE_OFFSET + declared.len()].copy_from_slice(&declared);
        data[BUILD_NUMBER_OFFSET..BUILD_NUMBER_OFFSET + 2].copy_from_slice(&67_u16.to_le_bytes());
        data
    }

    fn patched(stock: &[u8]) -> Vec<u8> {
        let image = m241_core::firmware::FirmwareImage::new(stock).expect("stock image parses");
        m241_core::firmware::plan(&image)
            .expect("the stock image is planned")
            .apply(stock)
            .expect("the plan applies")
    }

    /// A DA fixture the simulator feature can digest-check.
    ///
    /// The vendor DA binary is not in the repository (AGENTS.md §6), so the
    /// write path's tests use the test-only digest token. The file gate itself
    /// is covered by the CLI tests and `da.rs`.
    fn fake_da() -> (Vec<u8>, DaDigest) {
        let mut image = vec![0u8; DA_IMAGE_SIZE];
        image[..DA_IMAGE_HEAD.len()].copy_from_slice(&DA_IMAGE_HEAD);
        let digest = DaDigest::for_test_da(&m241_core::firmware::sha256_hex(&image));
        (image, digest)
    }

    /// Share one fake chip across several sessions in one test.
    #[derive(Debug, Clone)]
    struct SharedDa(Rc<RefCell<FakeDa>>);

    impl Transport for SharedDa {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.0.borrow_mut().read(buf)
        }
        fn write_all(&mut self, buf: &[u8]) -> Result<()> {
            self.0.borrow_mut().write_all(buf)
        }
        fn flush(&mut self) -> Result<()> {
            self.0.borrow_mut().flush()
        }
        fn clear_input(&mut self) -> Result<()> {
            self.0.borrow_mut().clear_input()
        }
        fn set_baud(&mut self, baud: u32) -> Result<()> {
            self.0.borrow_mut().set_baud(baud)
        }
        fn set_control_lines(&mut self, asserted: bool) -> Result<()> {
            self.0.borrow_mut().set_control_lines(asserted)
        }
    }

    fn request<'a>(
        backup: &'a [u8],
        image: &'a [u8],
        da: &'a [u8],
        digest: DaDigest,
        recover: bool,
    ) -> FlashRequest<'a> {
        FlashRequest {
            backup,
            image,
            da,
            da_digest: digest,
            confirmation: Confirmation::granted(),
            recover,
            assume_brom: true,
            vendor: None,
            unverified: None,
        }
    }

    #[test]
    fn a_dump_reads_the_firmware_range_and_never_pulses_the_control_lines() {
        let stock = stock_image();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&stock)));
        let mut last = (0, 0);
        let read = dump(SharedDa(fake.clone()), true, &mut |event| {
            if let Event::Dump { read, total } = event {
                last = (read, total);
            }
        })
        .expect("a dump from a BootROM-resident chip succeeds");
        assert_eq!(read, stock, "the dump is not the flash image");
        assert_eq!(last, (FIRMWARE_DUMP_LENGTH, FIRMWARE_DUMP_LENGTH));
        assert!(
            fake.borrow().control_lines().is_empty(),
            "the dump pulsing DTR/RTS would leave a streaming unit unresponsive"
        );
    }

    #[test]
    fn dump_patch_write_and_read_back_agree() {
        let stock = stock_image();
        let target = patched(&stock);
        let (da, digest) = fake_da();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&stock)));

        let backup = dump(SharedDa(fake.clone()), true, &mut |_| {}).expect("dump");
        assert_eq!(backup, stock);

        let mut peak_packets = 0usize;
        let mut peak_bytes = 0usize;
        let mut total = 0usize;
        let report = flash(
            SharedDa(fake.clone()),
            &request(&backup, &target, &da, digest.clone(), false),
            &mut |event| {
                if let Event::Write {
                    packets,
                    bytes,
                    total: announced,
                } = event
                {
                    peak_packets = peak_packets.max(packets);
                    peak_bytes = peak_bytes.max(bytes);
                    total = announced;
                }
            },
        )
        .expect("the write and its read-back must agree");

        assert_eq!(report.length, FLASH_WRITE_LENGTH);
        assert_eq!(report.verified, FLASH_WRITE_LENGTH);
        assert_eq!(report.packets, FLASH_WRITE_LENGTH.div_ceil(PACKET_SIZE));
        assert_eq!(
            peak_packets, report.packets,
            "the progress line saw every packet"
        );
        assert_eq!(peak_bytes, target.len(), "the progress line saw every byte");
        assert_eq!(total, target.len());
        assert_eq!(
            fake.borrow().memory(),
            &target[..],
            "the flash holds the image"
        );
    }

    #[test]
    fn a_read_back_that_disagrees_is_reported_and_the_backup_restores_the_unit() {
        let stock = stock_image();
        let target = patched(&stock);
        let (da, digest) = fake_da();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&stock)));
        let backup = dump(SharedDa(fake.clone()), true, &mut |_| {}).expect("dump");

        // A half-word that failed to program: the packets are all accepted, the
        // flash holds one wrong byte, and only the read-back notices.
        fake.borrow_mut().damaging_readback(0x40000, 0xFF);
        let error = flash(
            SharedDa(fake.clone()),
            &request(&backup, &target, &da, digest.clone(), false),
            &mut |_| {},
        )
        .expect_err("a read-back that disagrees must not be a success");
        assert!(
            error.to_string().contains("read-back differs"),
            "the failure does not name the read-back: {error}"
        );

        // `--recover`: the backup itself, markers only, whole-unit compare
        // skipped because the unit is now different by design.
        let report = flash(
            SharedDa(fake.clone()),
            &request(&backup, &stock, &da, digest.clone(), true),
            &mut |_| {},
        )
        .expect("recovery with the user's own dump succeeds");
        assert_eq!(report.verified, FLASH_WRITE_LENGTH);
        assert_eq!(
            fake.borrow().memory(),
            &backup[..],
            "the unit does not hold the backup after recovery"
        );
    }

    #[test]
    fn a_unit_that_does_not_hold_the_backup_is_refused_before_any_write_packet() {
        let stock = stock_image();
        let other = {
            let mut image = stock.clone();
            image[0x30000] ^= 0x01;
            image
        };
        let target = patched(&stock);
        let (da, digest) = fake_da();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&other)));
        let error = flash(
            SharedDa(fake.clone()),
            &request(&stock, &target, &da, digest, false),
            &mut |_| {},
        )
        .expect_err("a unit that differs from the backup must be refused");
        assert!(
            error.to_string().contains("differs from the backup"),
            "the refusal does not name the device comparison: {error}"
        );
        assert_eq!(
            fake.borrow().packets().len(),
            0,
            "a packet went out before the unit was compared with the backup"
        );
    }

    #[test]
    fn a_probe_settles_only_on_exactly_one_matching_page() {
        // The rule the `fw probe-da` report turns into "the image is at 0x…".
        // Zero matches and two matches are both "cannot tell", and picking one
        // of two would be a guess dressed as a measurement.
        assert_eq!(settled_address(&[]), None);
        assert_eq!(
            settled_address(&[PROBE_ADDRESSES[1]]),
            Some(PROBE_ADDRESSES[1])
        );
        assert_eq!(
            settled_address(&[PROBE_ADDRESSES[0], PROBE_ADDRESSES[1]]),
            None
        );
    }

    #[test]
    fn probe_da_reads_both_candidate_pages_through_the_fake_and_writes_no_flash() {
        let stock = stock_image();
        let (da, digest) = fake_da();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&stock)));
        let report = probe_da(
            SharedDa(fake.clone()),
            &da,
            digest,
            Confirmation::granted(),
            true,
            &mut |_| {},
        )
        .expect("the DA probe succeeds against the fake");
        assert_eq!(report.id.version, 0x0308);
        assert_eq!(
            report.settled,
            Some(PROBE_ADDRESSES[0]),
            "the fake holds the image at the DA's own view of offset 0"
        );
        assert_eq!(report.pages[0].first_bytes, Some(VECTOR));
        assert!(report.pages[0].matches_vector);
        assert!(
            !report.pages[1].matches_vector,
            "the second candidate is past the fixture and must not match"
        );
        assert!(
            fake.borrow().packets().is_empty(),
            "a probe sent a 0xD3/0xD5 packet"
        );
    }

    #[test]
    fn probe_bootrom_confirms_the_sync_without_touching_the_device() {
        let stock = stock_image();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&stock)));
        probe_bootrom(SharedDa(fake.clone()), true).expect("the fake answers the four sync probes");
        assert!(fake.borrow().packets().is_empty(), "a packet was sent");
        assert!(
            fake.borrow().control_lines().is_empty(),
            "the BootROM probe pulsed DTR/RTS"
        );
    }

    #[test]
    fn flow_brom_restart_and_da_restart_transition_fake_da() {
        let stock = stock_image();
        let fake = Rc::new(RefCell::new(FakeDa::with_firmware(&stock)));
        brom_restart(SharedDa(fake.clone()), true).expect("brom_restart succeeds");
        assert_eq!(fake.borrow().mode(), crate::simulator::Mode::Firmware);
        assert_eq!(fake.borrow().brom_restart_requests(), 1);
        assert!(fake.borrow().control_lines().is_empty());

        fake.borrow_mut()
            .set_modelled(crate::simulator::Modelled::DownloadAgent);
        da_restart(SharedDa(fake.clone())).expect("da_restart succeeds");
        assert!(fake.borrow().restarted());
        assert_eq!(fake.borrow().mode(), crate::simulator::Mode::Firmware);
    }

    #[test]
    fn vendor_flash_in_firmware_preserves_bt_mac_via_pmtk492_and_pmtk392() {
        use m241_core::firmware::{PROFILE_V1_13, TrailerKind};

        let unit_mac = [0x00, 0x1B, 0xC1, 0x11, 0x22, 0x33];
        let mut backup = stock_image();
        backup[crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN]
            .copy_from_slice(&unit_mac);

        // Vendor body carries FF:FF:FF:FF:FF:FF at 0xF8..0xFD.
        let mut vendor_body = stock_image()[..PROFILE_V1_13.body_size()].to_vec();
        vendor_body[crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN]
            .copy_from_slice(&UNSET_BT_MAC);
        let vendor = crate::da::vendor_for_test(
            &PROFILE_V1_13,
            &vendor_body,
            TrailerKind::VerifiedCrc32 {
                body_len: PROFILE_V1_13.body_size(),
                crc32: 0,
            },
        );
        let (da, digest) = fake_da();
        let fake = Rc::new(RefCell::new(
            FakeDa::in_firmware(&backup)
                .with_bt_mac(unit_mac)
                .restoring_per_unit_bytes([0x91, 0x1B, 0xD4, 0xCF]),
        ));

        let mut req = request(&backup, &vendor_body, &da, digest, false);
        req.assume_brom = false;
        req.vendor = Some(vendor);

        let mut mac_outcome = None;
        let report = flash_with_timings(
            SharedDa(fake.clone()),
            &req,
            PmtkTimings::fast(),
            &mut |event| {
                if let Event::MacProtection(method) = event {
                    mac_outcome = Some(method);
                }
            },
        )
        .expect("vendor flash primary NMEA MAC path succeeds");

        assert!(report.restarted);
        assert_eq!(report.restored_per_unit_bytes, 4);
        assert_eq!(
            mac_outcome,
            Some(MacProtectionMethod::PmtkRestored { mac: unit_mac })
        );
        let chip = fake.borrow();
        assert_eq!(chip.pmtk492_requests(), 1);
        assert_eq!(chip.pmtk392_requests(), &[unit_mac]);
        assert_eq!(chip.bt_mac(), unit_mac);
        assert_eq!(
            &chip.memory()[crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN],
            &unit_mac
        );
    }

    #[test]
    fn vendor_flash_falls_back_to_backup_mac_transplant_when_assume_brom_or_pmtk492_unavailable() {
        use m241_core::firmware::{PROFILE_V1_13, TrailerKind};

        let unit_mac = [0x00, 0x1B, 0xC1, 0x44, 0x55, 0x66];
        let mut backup = stock_image();
        backup[crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN]
            .copy_from_slice(&unit_mac);
        let mut vendor_body = stock_image()[..PROFILE_V1_13.body_size()].to_vec();
        vendor_body[crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN]
            .copy_from_slice(&UNSET_BT_MAC);
        let vendor = crate::da::vendor_for_test(
            &PROFILE_V1_13,
            &vendor_body,
            TrailerKind::VerifiedCrc32 {
                body_len: PROFILE_V1_13.body_size(),
                crc32: 0,
            },
        );
        let (da, digest) = fake_da();

        // Case 1: assume_brom = true
        let fake_brom = Rc::new(RefCell::new(FakeDa::with_firmware(&backup)));
        let mut req_brom = request(&backup, &vendor_body, &da, digest.clone(), false);
        req_brom.assume_brom = true;
        req_brom.vendor = Some(vendor);
        let mut warnings = Vec::new();
        let mut method_brom = None;
        flash_with_timings(
            SharedDa(fake_brom.clone()),
            &req_brom,
            PmtkTimings::fast(),
            &mut |event| match event {
                Event::Warning(w) => warnings.push(w),
                Event::MacProtection(m) => method_brom = Some(m),
                _ => {}
            },
        )
        .expect("assume_brom fallback succeeds");
        assert_eq!(
            method_brom,
            Some(MacProtectionMethod::TransplantedFromBackup { mac: unit_mac })
        );
        assert!(warnings.iter().any(|w| w.contains("--assume-brom")));
        assert_eq!(fake_brom.borrow().pmtk492_requests(), 0);
        assert_eq!(
            &fake_brom.borrow().memory()
                [crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN],
            &unit_mac
        );

        // Case 2: firmware streaming NMEA, but $PMTK492 unanswered -> fallback + unset MAC warning.
        let mut unset_backup = stock_image();
        unset_backup[crate::da::BT_MAC_OFFSET..crate::da::BT_MAC_OFFSET + BT_MAC_LEN]
            .copy_from_slice(&UNSET_BT_MAC);
        let fake_no492 = Rc::new(RefCell::new(
            FakeDa::in_firmware(&unset_backup).without_pmtk492(),
        ));
        let mut req_no492 = request(&unset_backup, &vendor_body, &da, digest, false);
        req_no492.assume_brom = false;
        req_no492.vendor = Some(vendor);
        let mut warnings2 = Vec::new();
        let mut method_no492 = None;
        flash_with_timings(
            SharedDa(fake_no492.clone()),
            &req_no492,
            PmtkTimings::fast(),
            &mut |event| match event {
                Event::Warning(w) => warnings2.push(w),
                Event::MacProtection(m) => method_no492 = Some(m),
                _ => {}
            },
        )
        .expect("pmtk492 failure fallback succeeds");
        assert_eq!(
            method_no492,
            Some(MacProtectionMethod::TransplantedFromBackup { mac: UNSET_BT_MAC })
        );
        assert!(
            warnings2.iter().any(|w| w.contains("FF:FF:FF:FF:FF:FF")),
            "expected unset MAC warning, got {warnings2:?}"
        );
    }
}
