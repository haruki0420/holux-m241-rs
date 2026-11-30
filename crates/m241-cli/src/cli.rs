//! The argument grammar: `m241 <subject> <verb>`.
//!
//! Subjects group commands by what they act on, so the help reads as a map of
//! the device rather than a list of verbs:
//!
//! ```text
//!   m241 device  ports | info | doctor
//!   m241 fw      dump  | patch | flash | probe-da | da-restart
//!   m241 log     info  | download | read | edit | erase | geotag | kmz
//!   m241 nmea    repair | proxy
//! ```
//!
//! Nothing here does any work. The grammar is separate from the handlers so a
//! test can assert what a command line parses to without opening a port, and so
//! the handler for one verb is not buried in the middle of the enum that
//! describes all seventeen.
//!
//! The rules below from `docs/reference/02-cli.md` are enforced here rather than
//! in a handler, because clap can produce the documented exit code 2 for them:
//!
//! * `fw patch --dry-run` needs no `-o`, but a real run does;
//! * `log geotag --scope selected` needs at least one `--photo`, and
//!   `--scope by-camera` needs both `--camera-make` and `--camera-model`;
//! * the value of a flag is validated while parsing, so a typo is a usage error
//!   (exit 2) rather than a runtime failure halfway through a file. Concretely:
//!   `--format` must be one of the five `ExportFormat` names; `--utc-offset-days`
//!   and `--offset-days` must be `auto` or a signed number of days that fits an
//!   `i32` (negative values need `allow_hyphen_values` to be seen as values at
//!   all); and `fw dump --length` must be a positive, even count that does not
//!   run off the end of the 32-bit BootROM address space from `BASE_ADDR_FIRMWARE`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use m241_core::ExportFormat;
use m241_core::log::CoordFormat;
use m241_core::log::geotag::{CameraModel, GeotagOptions, PhotoShiftScope, PhotoTimeShift};
use m241_core::protocol::brom::BASE_ADDR_FIRMWARE;

use crate::cal::{self, OffsetSpec};

/// How many bytes `fw dump` reads from the firmware base when `--length` is not
/// given, and the default the handler falls back to.
///
/// The measured V1.13 image is exactly this long. A V1.12 unit's image is 308
/// bytes shorter (406,312), so `--length 406312` is the right command there;
/// reading the longer default on a V1.12 unit reads 308 bytes of whatever
/// follows the image, which the patch planner then rejects on size rather than
/// silently patching.
pub const DEFAULT_DUMP_LENGTH: usize = 406_620;

#[derive(Debug, Parser)]
#[command(
    name = "m241",
    version,
    about = "Repair and read a Holux M-241 GPS logger",
    long_about = "Repairs the GPS week-number-rollover date bug on a Holux M-241, \
                  and reads the track log off the device.\n\n\
                  Everything except the hardware commands runs offline.",
    propagate_version = true
)]
pub struct Cli {
    /// Print extra detail on stderr.
    #[arg(long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// The device itself: ports, identity, environment.
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
    /// The firmware image: dump, patch, flash.
    Fw {
        #[command(subcommand)]
        command: FwCommand,
    },
    /// The track log: download, inspect, convert.
    Log {
        #[command(subcommand)]
        command: LogCommand,
    },
    /// NMEA streams: repair dates, relay to another program.
    Nmea {
        #[command(subcommand)]
        command: NmeaCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum DeviceCommand {
    /// List serial ports and flag likely M-241 cables.
    Ports(PortsOptions),
    /// Ask the logger for its firmware version and model.
    Info(InfoOptions),
    /// Diagnose the environment and the device.
    Doctor(DoctorOptions),
}

#[derive(Debug, Args)]
pub struct DoctorOptions {
    /// Probe the logger at this serial port (or `auto` for the only likely cable).
    #[arg(long, value_name = "PORT|auto")]
    pub port: Option<String>,

    /// Inspect a folder of Holux files (read-only, bounded depth) by SHA-256 and size.
    #[arg(long, value_name = "DIR")]
    pub from_drop: Option<PathBuf>,

    /// Copy only an identified `DA_v3.8.4.bin` from `--from-drop` into this directory.
    #[arg(long, requires = "from_drop", value_name = "DIR")]
    pub extract_to: Option<PathBuf>,

    /// Allow overwriting an existing `DA_v3.8.4.bin` under `--extract-to`.
    ///
    /// No `requires`: `--force` on its own is an accepted no-op, because it is
    /// also the documented flag for the other writing commands and a script that
    /// passes it to every command must not fail on the one that happens to have
    /// nothing to overwrite.
    #[arg(long)]
    pub force: bool,

    /// Print one JSON object instead of labelled diagnostic lines.
    #[arg(long)]
    pub json: bool,
}

impl Default for DoctorOptions {
    /// The defaults clap uses, so a test builds the same command the parser does.
    fn default() -> Self {
        Self {
            port: None,
            from_drop: None,
            extract_to: None,
            force: false,
            json: false,
        }
    }
}

#[derive(Debug, Default, Args)]
pub struct PortsOptions {
    /// Print one JSON object instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct InfoOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

impl Default for InfoOptions {
    /// The defaults clap uses, so a test builds the same command the parser does.
    fn default() -> Self {
        Self {
            port: String::from("auto"),
            json: false,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum FwCommand {
    /// Read the firmware off the device (read-only, safe).
    Dump(DumpOptions),
    /// Apply the WNRO and version-marker patch to a dumped image.
    Patch(PatchOptions),
    /// Write a firmware image back (destructive; `--dry-run` writes nothing).
    Flash(FlashOptions),
    /// Load the DA and read the two candidate firmware bases through it.
    ///
    /// **Writes no flash.** The DA is loaded into the chip's RAM and reads the
    /// two addresses the DA-side firmware base could be, so the start address
    /// `fw flash` refuses on can be settled by measurement.
    ProbeDa(ProbeDaOptions),
    /// Restart a unit left running the DA (`0xD9`); writes no flash.
    ///
    /// Sends the one-byte `0xD9` and does not wait for a reply. `0xD9` boots
    /// the firmware; it neither erases nor programs flash, so no `--yes` is
    /// needed, and DTR/RTS are never touched. Use it when a failed DA phase
    /// left the unit unresponsive instead of removing the battery.
    DaRestart(DaRestartOptions),
    /// Soft-restart a unit waiting in BootROM via `0xA1` WRITE16 (`FUN_00101920`).
    ///
    /// Writes the three measured reset registers in RAM/chip control space so
    /// the unit boots its firmware without removing the battery. Writes no flash,
    /// requires no `--yes`, and never touches DTR/RTS.
    BromRestart(BromRestartOptions),
}

/// `m241 fw flash`: check an image against a backup, or write it.
///
/// The position argument is the image, and `--backup` is the dump that was taken
/// first — `AGENTS.md` §2.3 makes the second mandatory, so it is not optional
/// here. `--dry-run` is the only thing that does not need a port: it reads the
/// two files, accepts or refuses the image, and prints the plan.
#[derive(Debug, Args)]
pub struct FlashOptions {
    /// The image to write: your own backup with the WNRO patch applied.
    #[arg(value_name = "IMAGE")]
    pub image: PathBuf,

    /// Your own dump of the unit, taken before anything was written. Required:
    /// it is how a failed write is undone.
    #[arg(long, value_name = "FILE")]
    pub backup: PathBuf,

    /// The vendor download agent (`DA_v3.8.4.bin`, 14,896 bytes).
    ///
    /// Required for a real write because the DA has to be loaded into the
    /// chip's RAM before it can program flash. Not used by `--dry-run`.
    #[arg(long, value_name = "FILE", required_unless_present = "dry_run")]
    pub da: Option<PathBuf>,

    /// Check the image and print the write plan; open no port and send nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Recovery mode: write `--backup` itself back over a unit a failed write
    /// left different. Requires the image to be byte-identical to the backup
    /// and skips the whole-unit comparison, which a partial unit cannot pass.
    /// `AGENTS.md` §2.5 covers this write-capable run.
    #[arg(long, conflicts_with = "dry_run")]
    pub recover: bool,

    /// Allow the pinned official V1.13 or V1.12 vendor image, identified by its
    /// full SHA-256. This is not the normal backup-diff path: it overwrites the
    /// unit's per-unit data. A real write requires `--yes`; `--dry-run` does
    /// not. `AGENTS.md` §2.3 / §2.5.
    #[arg(long, conflicts_with_all = ["recover", "allow_unverified"])]
    pub allow_vendor: bool,

    /// Allow any physically valid image (non-empty, even length, <= 512 KiB)
    /// that is outside the strict backup-diff and official vendor gates.
    /// Unverified by this project; a real write requires `--yes`.
    #[arg(long, conflicts_with_all = ["recover", "allow_vendor"])]
    pub allow_unverified: bool,

    /// Confirm the write. There is no typed prompt in this build, so this is
    /// the only confirmation input; `AGENTS.md` §2.5 governs who may pass it.
    #[arg(long)]
    pub yes: bool,

    /// The chip is already in the BootROM; send the sync without `$PMTK180`.
    #[arg(long)]
    pub assume_brom: bool,

    /// Serial port for a real write, or `auto` for the only likely cable.
    ///
    /// Not used by `--dry-run`, which opens no port at all.
    #[arg(long, default_value = "auto", value_name = "PORT|auto")]
    pub port: String,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DumpOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// Where to write the image.
    #[arg(short, long)]
    pub output: PathBuf,

    /// How many bytes to read from the firmware base.
    ///
    /// The measured V1.13 image is 406,620 bytes; the V1.12 image is 406,312.
    #[arg(long, default_value_t = DEFAULT_DUMP_LENGTH, value_parser = parse_dump_length)]
    pub length: usize,

    /// The chip is already in the BootROM; send the sync without `$PMTK180`.
    #[arg(long)]
    pub assume_brom: bool,

    /// Overwrite an existing output file.
    #[arg(long)]
    pub force: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

/// `m241 fw probe-da`: load the DA and read the two candidate bases.
#[derive(Debug, Args)]
pub struct ProbeDaOptions {
    /// The vendor download agent (`DA_v3.8.4.bin`, 14,896 bytes).
    ///
    /// Never committed here: it is a copy of MediaTek's binary that the user
    /// obtains from the vendor package.
    #[arg(long, value_name = "FILE")]
    pub da: PathBuf,

    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// Confirm loading the DA; without it the command stops before opening a port.
    ///
    /// The load only writes the chip's RAM, but the DA it starts can drive the
    /// flash, so the hand-over is still an action that was asked for.
    #[arg(long)]
    pub yes: bool,

    /// The chip is already in the BootROM; send the sync without `$PMTK180`.
    #[arg(long)]
    pub assume_brom: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

/// `m241 fw da-restart`: send the DA's one-byte `0xD9` restart.
#[derive(Debug, Args)]
pub struct DaRestartOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,
}

/// `m241 fw brom-restart`: soft-restart from BootROM into firmware via `0xA1`.
#[derive(Debug, Args)]
pub struct BromRestartOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// The chip is already in the BootROM; send the sync without `$PMTK180`.
    #[arg(long)]
    pub assume_brom: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PatchOptions {
    /// The dumped image to patch. Never modified.
    pub source: PathBuf,

    /// Where to write the patched image. Required unless `--dry-run`.
    #[arg(short, long, required_unless_present = "dry_run")]
    pub output: Option<PathBuf>,

    /// Print the plan and write nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum LogCommand {
    /// Summarise a dumped track log.
    Info(LogInfoOptions),
    /// Read the track log off the device.
    Download(DownloadOptions),
    /// Convert a dumped track log to GPX, KML, CSV, NMEA or JSON.
    Read(LogReadOptions),
    /// Save or re-run the settings for one export.
    Project {
        #[command(subcommand)]
        command: LogProjectCommand,
    },
    /// Split, merge or trim the points of a dumped track log.
    Edit(LogEditOptions),
    /// Erase the track log on the device (destructive).
    Erase(EraseOptions),
    /// Write capture coordinates into photos' EXIF data.
    Geotag(LogGeotagOptions),
    /// Bundle a dumped track log and its photos into a KMZ archive.
    Kmz(LogKmzOptions),
}

/// The `--scope` value that reads `--photo`: `07-eztour-spec.ja.md` §6.1-7's
/// `selPhotos`.
///
/// The spelling lives in one constant because `--scope`'s possible values,
/// [`ShiftScopeArg::label`] and the `required_if_eq` conditions must agree; a
/// test pins the label against the value clap accepts.
const SCOPE_SELECTED: &str = "selected";
/// The `--scope` value that reads the camera flags: the spec's `byCamera`.
const SCOPE_BY_CAMERA: &str = "by-camera";

/// Which photos a `log geotag` clock shift moves: `07-eztour-spec.ja.md` §6.1-7's
/// three scopes, spelled the way `--scope` accepts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ShiftScopeArg {
    /// Every photo (the default).
    #[default]
    All,
    /// Only the photos named with `--photo`.
    Selected,
    /// Only photos whose Exif `Make` and `Model` both equal the camera flags.
    ByCamera,
}

impl ShiftScopeArg {
    /// The value `--scope` takes, for output.
    ///
    /// Deliberately the same words as the `ValueEnum` spellings: a test
    /// compares this with `clap`'s possible value, so renaming a variant fails
    /// to compile the test rather than silently changing a `required_if_eq`
    /// condition.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Selected => SCOPE_SELECTED,
            Self::ByCamera => SCOPE_BY_CAMERA,
        }
    }
}

/// The coordinate display format `--coord-format` selects
/// (`07-eztour-spec.ja.md` §3.3, §3.6).
///
/// Three of the fourteen codes ezTour's `CoorCvt32.dll` offers are enough for
/// this toolkit: decimal degrees with a hemisphere letter, degrees-minutes-
/// seconds, and WGS84 UTM. The other eleven are national grids for countries
/// this logger was not sold in, and the DLL's user-defined code has no
/// definition to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum CoordFormatArg {
    /// `N 35.68123600°`.
    #[default]
    Decimal,
    /// `N 35°40'52.450"`.
    Dms,
    /// `54S 388436E 3949294N`.
    Utm,
}

impl CoordFormatArg {
    /// The core formatter this flag selects.
    #[must_use]
    pub const fn to_core(self) -> CoordFormat {
        match self {
            Self::Decimal => CoordFormat::Decimal,
            Self::Dms => CoordFormat::Dms,
            Self::Utm => CoordFormat::Utm,
        }
    }

    /// The value `--coord-format`'s value enum uses, for output and tests.
    ///
    /// The same words as the variants so a `required_if_eq` or a documented
    /// spelling cannot drift; a test pins this against clap's accepted values.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Decimal => "decimal",
            Self::Dms => "dms",
            Self::Utm => "utm",
        }
    }
}

#[derive(Debug, Args)]
pub struct LogGeotagOptions {
    /// The raw dump `m241 log download` wrote.
    #[arg(value_name = "LOG")]
    pub log: PathBuf,

    /// One or more photo files or directories to geotag.
    #[arg(required = true, num_args = 1.., value_name = "PHOTOS")]
    pub photos: Vec<PathBuf>,

    /// Largest accepted difference between photo capture time and track point, in seconds.
    #[arg(
        long,
        default_value_t = m241_core::log::geotag::DEFAULT_MAX_GAP_SECONDS,
        value_name = "SECONDS"
    )]
    pub max_gap: u32,

    /// Do not write a `<photo>_original` backup before replacing a photo.
    ///
    /// The backup is on by default: a rewrite replaces the only copy of the
    /// photo, and losing it cannot be undone from the tagged file. The flag
    /// exists for a caller that already has its own copy.
    #[arg(long)]
    pub no_backup: bool,

    /// Group matched photos that landed within this many metres of each other,
    /// as ezTour's `groupPhotoDistance` does (`07-eztour-spec.ja.md` §6.1-5).
    ///
    /// Off when omitted. The specification records that ezTour ships a non-zero
    /// default but not what it is, so this command chooses no grouping rather
    /// than a guessed threshold.
    #[arg(
        long,
        value_parser = parse_positive_distance,
        value_name = "METRES"
    )]
    pub group_photo_distance: Option<f64>,

    /// Days to add to every track timestamp, or `auto` to detect a WNRO-shifted log.
    #[arg(
        long,
        allow_hyphen_values = true,
        value_parser = cal::parse_offset,
        default_value = "auto"
    )]
    pub utc_offset_days: OffsetSpec,

    /// Camera clock offset from UTC in minutes (for example `540` for UTC+9) when EXIF `DateTimeOriginal` is in local time.
    #[arg(
        long,
        allow_hyphen_values = true,
        default_value_t = 0,
        value_name = "MINUTES"
    )]
    pub tz_offset_minutes: i32,

    /// Shift the clock of the photos in `--scope` by whole days.
    ///
    /// The four `--shift-*` values are summed, so `--shift-seconds 90` is the
    /// one-flag (bulk) form. `--tz-offset-minutes` moves only the track the
    /// photos are matched against, so it is independent and may be given too.
    #[arg(
        long,
        allow_hyphen_values = true,
        default_value_t = 0,
        value_name = "DAYS"
    )]
    pub shift_days: i64,

    /// Shift the clock of the photos in `--scope` by whole hours.
    #[arg(
        long,
        allow_hyphen_values = true,
        default_value_t = 0,
        value_name = "HOURS"
    )]
    pub shift_hours: i64,

    /// Shift the clock of the photos in `--scope` by whole minutes.
    #[arg(
        long,
        allow_hyphen_values = true,
        default_value_t = 0,
        value_name = "MINUTES"
    )]
    pub shift_minutes: i64,

    /// Shift the clock of the photos in `--scope` by seconds.
    #[arg(
        long,
        allow_hyphen_values = true,
        default_value_t = 0,
        value_name = "SECONDS"
    )]
    pub shift_seconds: i64,

    /// Which photos the shift moves. The `--shift-*` flags are the operation:
    /// a `--scope` with an all-zero shift moves nothing.
    ///
    /// `--photo` is read by `selected` and the camera flags by `by-camera`; a
    /// flag given under another scope is reported and ignored.
    #[arg(long, value_enum, default_value = "all", value_name = "SCOPE")]
    pub scope: ShiftScopeArg,

    /// Select a photo out of `<PHOTOS>` to move, for `--scope selected`;
    /// repeatable.
    ///
    /// The value is compared with the paths `<PHOTOS>` expands to, so a
    /// directory contributes `<DIR>/<NAME>` and a bare file name selects
    /// nothing. A run in which no `--photo` matches is an error rather than a
    /// silent no-op.
    #[arg(long, value_name = "PATH", required_if_eq("scope", SCOPE_SELECTED))]
    pub photo: Vec<PathBuf>,

    /// Exif `Make` a photo must carry under `--scope by-camera`.
    ///
    /// Both camera flags are required by that scope, because the match is the
    /// exact pair of tags rather than a substring.
    #[arg(long, value_name = "MAKE", required_if_eq("scope", SCOPE_BY_CAMERA))]
    pub camera_make: Option<String>,

    /// Exif `Model` a photo must carry under `--scope by-camera`.
    #[arg(long, value_name = "MODEL", required_if_eq("scope", SCOPE_BY_CAMERA))]
    pub camera_model: Option<String>,

    /// Print the plan and modify no photos.
    #[arg(long)]
    pub dry_run: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

impl LogGeotagOptions {
    /// The matching and backup settings these flags describe.
    ///
    /// One place builds the core options so a handler cannot miss a flag: the
    /// backup default and the grouping threshold both live here, and the tests
    /// assert on this value rather than on a second copy in the handler.
    /// `photo_shift_seconds` is left at zero because `log geotag` passes the
    /// shift to the re-matching planner instead.
    #[must_use]
    pub fn geotag_options(&self) -> GeotagOptions {
        GeotagOptions {
            max_gap_seconds: self.max_gap,
            keep_backup: !self.no_backup,
            group_distance_meters: self.group_photo_distance,
            ..GeotagOptions::default()
        }
    }

    /// The clock movement the four `--shift-*` flags add up to.
    ///
    /// The single-value form is `--shift-seconds` alone. `--tz-offset-minutes`
    /// is deliberately not part of this sum: it moves the matching track, not a
    /// photo's clock, so the two adjustments are independent.
    #[must_use]
    pub fn photo_time_shift(&self) -> PhotoTimeShift {
        PhotoTimeShift {
            days: self.shift_days,
            hours: self.shift_hours,
            minutes: self.shift_minutes,
            seconds: self.shift_seconds,
        }
    }

    /// The photos `--scope` selects, from the flags that scope reads.
    #[must_use]
    pub fn photo_shift_scope(&self) -> PhotoShiftScope {
        match self.scope {
            ShiftScopeArg::All => PhotoShiftScope::AllPhotos,
            ShiftScopeArg::Selected => PhotoShiftScope::SelectedPhotos(self.photo.clone()),
            ShiftScopeArg::ByCamera => PhotoShiftScope::ByCamera(CameraModel {
                make: self.camera_make.clone(),
                model: self.camera_model.clone(),
            }),
        }
    }

    /// The flags given here that belong to a different `--scope`, with that
    /// scope.
    ///
    /// The grammar is the one place that knows which flag belongs to which
    /// scope; the handler only reports what this returns, so adding a scope
    /// does not add a third copy of the table.
    #[must_use]
    pub fn flags_for_other_scopes(&self) -> Vec<(&'static str, ShiftScopeArg)> {
        let mut others = Vec::new();
        if self.scope != ShiftScopeArg::Selected && !self.photo.is_empty() {
            others.push(("--photo", ShiftScopeArg::Selected));
        }
        if self.scope != ShiftScopeArg::ByCamera && self.camera_make.is_some() {
            others.push(("--camera-make", ShiftScopeArg::ByCamera));
        }
        if self.scope != ShiftScopeArg::ByCamera && self.camera_model.is_some() {
            others.push(("--camera-model", ShiftScopeArg::ByCamera));
        }
        others
    }
}

#[derive(Debug, Args)]
pub struct LogKmzOptions {
    /// The raw dump `m241 log download` wrote.
    pub log: PathBuf,

    /// Photo files or directories to embed, matched to track points by capture
    /// time. A directory contributes its immediate regular files.
    #[arg(value_name = "PHOTOS")]
    pub photos: Vec<PathBuf>,

    /// Where to write the archive.
    #[arg(short, long, value_name = "FILE")]
    pub output: PathBuf,

    /// Largest long edge an embedded photo may keep, in pixels.
    ///
    /// A photo over the limit is scaled down and re-encoded, which drops its
    /// EXIF; one at or under it keeps its exact bytes.
    #[arg(long, value_parser = parse_photo_edge, value_name = "PIXELS")]
    pub max_photo_edge: Option<u32>,

    /// Largest accepted difference between photo capture time and track point,
    /// in seconds. A photo farther away is not embedded.
    #[arg(
        long,
        default_value_t = m241_core::log::geotag::DEFAULT_MAX_GAP_SECONDS,
        value_name = "SECONDS"
    )]
    pub max_gap: u32,

    /// Days to add to every track timestamp, or `auto` to detect a WNRO-shifted log.
    ///
    /// Matching photos against a stale log would otherwise never find a point:
    /// `auto` is what makes a photo from an unpatched unit line up.
    #[arg(
        long,
        allow_hyphen_values = true,
        value_parser = cal::parse_offset,
        default_value = "auto"
    )]
    pub utc_offset_days: OffsetSpec,

    /// Camera clock offset from UTC in minutes (for example `540` for UTC+9)
    /// when EXIF `DateTimeOriginal` is in local time.
    ///
    /// Matching moves a copy of the track into the camera's clock; the archive
    /// itself stays UTC, including the time recorded for each photo.
    #[arg(
        long,
        allow_hyphen_values = true,
        default_value_t = 0,
        value_name = "MINUTES"
    )]
    pub tz_offset_minutes: i32,

    /// Also store an `icon/<name>` thumbnail beside each embedded photo, with
    /// this long edge in pixels.
    ///
    /// Bare `--icons` uses 64 px; `--icons 128` asks for 128. A thumbnail is
    /// drawn in a map balloon rather than viewed full screen, so 64 px is large
    /// enough to recognise the frame and small enough that a folder of photos
    /// adds little to the archive. Without the flag the archive has no `icon/`
    /// entries, which is the shape `export_kmz` has always written.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "64",
        value_parser = parse_positive_pixels,
        value_name = "PIXELS"
    )]
    pub icons: Option<u32>,
}

#[derive(Debug, Args)]
pub struct LogInfoOptions {
    /// The raw dump `m241 log download` wrote.
    pub file: PathBuf,

    /// How to render the start and end coordinates.
    #[arg(long, value_enum, default_value = "decimal", value_name = "FORMAT")]
    pub coord_format: CoordFormatArg,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DownloadOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// Where to write the raw dump.
    #[arg(short, long)]
    pub output: PathBuf,

    /// Overwrite an existing output file.
    #[arg(long)]
    pub force: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct EraseOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// Where to save the copy that is taken before the log is erased.
    ///
    /// Required, and written before `$PMTK182,6` is considered: an erase
    /// without a copy is the one mistake this command must not make.
    #[arg(short, long)]
    pub output: PathBuf,

    /// Overwrite an existing output file.
    #[arg(long)]
    pub force: bool,

    /// Erase the log after saving it; without this the download still runs.
    #[arg(long)]
    pub yes: bool,

    /// Print one JSON object instead of labelled lines.
    #[arg(long)]
    pub json: bool,
}

/// `m241 log read`: one dumped log, converted and written out.
#[derive(Debug, Args)]
pub struct LogReadOptions {
    /// The raw dump `m241 log download` wrote, an NMEA 0183 capture with `--nmea`,
    /// or a GPX/KML document or KMZ archive with `--gpx` / `--kml` / `--kmz`.
    pub file: PathBuf,

    /// Read the input as an NMEA 0183 capture instead of a raw dump.
    #[arg(long)]
    pub nmea: bool,

    /// Read the input as a GPX 1.0/1.1 document instead of a raw dump.
    ///
    /// The way in for a track exported by ezTour or another tool. `<trkpt>`
    /// elements (with `ele`, `time`, `speed`) become points; `<wpt>` waypoints
    /// are **not** read, because a saved place is a different kind of object
    /// from a recorded position. A document with no `<trkpt>` is an error (exit
    /// 1) rather than an empty export with exit 0.
    #[arg(long, conflicts_with_all = ["nmea", "kml", "kmz", "cache"])]
    pub gpx: bool,

    /// Read the input as a KML 2.0/2.2 document instead of a raw dump.
    ///
    /// Reads the `<coordinates>` of every `<Point>` and `<LineString>`;
    /// namespace prefixes are ignored, so both KML namespaces load. A KML
    /// records a shape rather than a time series, so an imported point carries
    /// a position and an optional height but no timestamp or speed. A document
    /// with no geometry is an error, as an empty GPX is.
    #[arg(long, conflicts_with_all = ["nmea", "gpx", "kmz", "cache"])]
    pub kml: bool,

    /// Read the input as a KMZ archive (a ZIP holding `doc.kml`).
    ///
    /// The archive's `doc.kml` is read as KML; when that name is absent the
    /// first `.kml` entry is used. Stored and deflated entries are both read.
    #[arg(long, conflicts_with_all = ["nmea", "gpx", "kml", "cache"])]
    pub kmz: bool,

    /// Output format.
    #[arg(long, value_parser = parse_format, default_value = "gpx")]
    pub format: ExportFormat,

    /// Write the summary-plus-point-table CSV report instead of the point CSV.
    ///
    /// Exclusive with `--format`: the report is a different document, not a
    /// sixth `--format` value. Its point table reuses the twelve point columns;
    /// the summary rows above it are this project's own layout.
    #[arg(long, conflicts_with_all = ["format", "html", "rtf"])]
    pub csv_report: bool,

    /// Write one static HTML page: an inline SVG map and the summary table.
    ///
    /// No tiles, no JavaScript and no external request: the track's own
    /// coordinates are drawn in an equirectangular projection with a scale bar
    /// and an attribution line, so the file stays readable offline. Exclusive
    /// with `--format`, `--csv-report` and `--rtf`.
    #[arg(long, conflicts_with_all = ["format", "csv_report", "rtf"])]
    pub html: bool,

    /// Write an RTF report: the summary and a table of every point.
    ///
    /// RTF opens in any word processor and prints without a template. Text is
    /// escaped for the format (`\`, `{`, `}`, and non-ASCII as `\uN?`).
    /// Exclusive with `--format`, `--csv-report` and `--html`.
    #[arg(long, conflicts_with_all = ["format", "csv_report", "html"])]
    pub rtf: bool,

    /// How to render the start and end coordinates in the report on stderr and
    /// in `--format json`'s `position` object.
    ///
    /// GPX, KML, CSV and NMEA each define their own coordinate encoding
    /// (decimal degrees, or `ddmm.mmmm` for NMEA), so this flag does not rewrite
    /// them; it selects the display form of the two positions this command
    /// announces.
    #[arg(long, value_enum, default_value = "decimal", value_name = "FORMAT")]
    pub coord_format: CoordFormatArg,

    /// Keep every Nth point, plus the last one (point thinning).
    ///
    /// ezTour asks whether to simplify GPX before an upload (`07-eztour-spec.ja.md`
    /// §2) without defining the rule; this is the stride form, so which points
    /// survive is predictable from the number alone. `1` keeps every point,
    /// which is the same as omitting the flag: nothing is thinned and no
    /// `simplify` fact is reported.
    #[arg(long, value_parser = parse_stride, value_name = "N")]
    pub simplify: Option<usize>,

    /// Cache the parsed dump in this JSON file, or read it back when it matches.
    ///
    /// The cache records the input's length and a 64-bit content hash, so a
    /// changed dump is re-parsed rather than served stale. A hit replays the
    /// stored parse report as the same warnings a fresh parse prints, and an
    /// unreadable or older cache is a warning and a re-parse. It is this
    /// project's own format and is not ezTour's `.tki`; only a raw dump can be
    /// cached.
    #[arg(long, conflicts_with_all = ["nmea", "gpx", "kml", "kmz"], value_name = "FILE")]
    pub cache: Option<PathBuf>,

    /// Where to write the converted track; stdout when omitted.
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Days to add to every timestamp, or `auto` to detect a WNRO-shifted log.
    ///
    /// `auto` is a rule for a raw dump: it shifts a log whose newest record
    /// falls in the window an unpatched unit emits (1999-08-22 to 2019-04-06).
    /// **It is never applied to an imported document** (`--gpx`, `--kml` or
    /// `--kmz`): another tool's document can be genuinely historical, so its
    /// dates are kept as written and a warning names the day count that would
    /// shift them. Pass an explicit number to shift either input, including a
    /// negative one to undo a shift.
    ///
    /// `allow_hyphen_values` is what makes `--utc-offset-days -7168` a value
    /// rather than an unknown flag: a negative shift is the normal way to undo
    /// one applied by mistake.
    #[arg(
        long,
        allow_hyphen_values = true,
        value_parser = cal::parse_offset,
        default_value = "auto"
    )]
    pub utc_offset_days: OffsetSpec,
}

#[derive(Debug, Subcommand)]
pub enum LogProjectCommand {
    /// Save the log, photo folder and export settings as one file.
    Save(LogProjectSaveOptions),
    /// Read the log a project names and write its export.
    Load(LogProjectLoadOptions),
}

/// `m241 log project save`: write a project file without opening the log.
///
/// A relative path is stored relative to the project file's directory, so
/// `load` finds the same file from any working directory; an absolute path is
/// stored as given.
#[derive(Debug, Args)]
pub struct LogProjectSaveOptions {
    /// Where to write the project file.
    pub project: PathBuf,
    /// The log `project load` reads: a raw dump, or an NMEA capture with `--nmea`.
    pub log: PathBuf,
    /// Where `project load` writes the converted track.
    pub output: PathBuf,
    /// Export format `project load` writes.
    #[arg(long, value_parser = parse_format, default_value = "gpx")]
    pub format: ExportFormat,
    /// Write a KMZ archive instead; requires `--photos`.
    #[arg(long)]
    pub kmz: bool,
    /// Read the log as an NMEA 0183 capture instead of a raw dump.
    #[arg(long, conflicts_with = "kmz")]
    pub nmea: bool,
    /// Photo folder the project matches into a KMZ.
    #[arg(long)]
    pub photos: Option<PathBuf>,
    /// Day correction stored for the log's timestamps.
    #[arg(long, allow_hyphen_values = true, default_value_t = 0)]
    pub utc_offset_days: i32,
}

/// `m241 log project load`: apply a saved project.
#[derive(Debug, Args)]
pub struct LogProjectLoadOptions {
    /// The project file to read.
    pub project: PathBuf,
}

/// `m241 log edit`: one pure edit of a dumped track log, then export it.
///
/// Exactly one of the three operations must be given. They are exclusive
/// because each is a single [`m241_core::log::edit::TrackEditor`] operation: a
/// command line that asked for two would produce a result no single invocation
/// could describe, and the user could not tell which half failed.
#[derive(Debug, Args)]
#[command(group(
    clap::ArgGroup::new("operation")
        .required(true)
        .multiple(false)
        .args(["split_at", "merge", "delete"])
))]
pub struct LogEditOptions {
    /// The raw dump `m241 log download` wrote.
    pub log: PathBuf,

    /// Split the log into its first N points and the rest, writing the second
    /// half to a sibling file with `-2` before its extension (`track-2.gpx`).
    #[arg(long, value_name = "N")]
    pub split_at: Option<usize>,

    /// Another log dump to join. Repeat the flag for several dumps; they are
    /// ordered by their earliest point, not by the order they are listed.
    #[arg(long, value_name = "FILE")]
    pub merge: Vec<PathBuf>,

    /// Comma-separated point indices to delete, counted from zero (`3,5,9`).
    #[arg(long, value_delimiter = ',', value_name = "INDICES")]
    pub delete: Vec<usize>,

    /// Output format.
    #[arg(long, value_parser = parse_format, default_value = "gpx")]
    pub format: ExportFormat,

    /// Where to write the edited track. Required: a split writes two files.
    #[arg(short, long)]
    pub output: PathBuf,
}

#[derive(Debug, Subcommand)]
pub enum NmeaCommand {
    /// Repair the dates in a captured NMEA file or stream.
    Repair(RepairOptions),
    /// Relay a live NMEA stream with corrected dates.
    Proxy(ProxyOptions),
}

#[derive(Debug, Args)]
pub struct ProxyOptions {
    /// Serial port, or `auto` to pick the only likely cable.
    #[arg(long, default_value = "auto")]
    pub port: String,

    /// Serial baud rate of the live NMEA stream.
    #[arg(long, default_value_t = m241_core::protocol::pmtk::NMEA_BAUD)]
    pub baud: u32,

    /// Days to add to every date, or `auto` to fix only stale dates.
    #[arg(
        long,
        allow_hyphen_values = true,
        value_parser = cal::parse_offset,
        default_value = "auto"
    )]
    pub offset_days: OffsetSpec,

    /// Relay repaired NMEA lines to standard output (default when `--bind` is omitted).
    #[arg(long)]
    pub stdout: bool,

    /// Bind a TCP server relaying repaired NMEA lines to connected clients.
    #[arg(long, value_name = "HOST:PORT")]
    pub bind: Option<String>,

    /// Allow `--bind` to listen on a non-loopback address.
    #[arg(long)]
    pub allow_non_loopback: bool,

    /// Stop after relaying this many lines.
    #[arg(long, value_name = "N")]
    pub max_lines: Option<usize>,
}

impl Default for ProxyOptions {
    /// The defaults clap uses, so a test builds the same command the parser does.
    fn default() -> Self {
        Self {
            port: String::from("auto"),
            baud: m241_core::protocol::pmtk::NMEA_BAUD,
            offset_days: OffsetSpec::Auto,
            stdout: false,
            bind: None,
            allow_non_loopback: false,
            max_lines: None,
        }
    }
}

#[derive(Debug, Args)]
pub struct RepairOptions {
    /// The captured stream; `-` reads standard input.
    #[arg(default_value = "-")]
    pub input: String,

    /// Where to write the repaired stream; standard output when omitted.
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Days to add to every date, or `auto` to fix only stale dates.
    #[arg(
        long,
        allow_hyphen_values = true,
        value_parser = cal::parse_offset,
        default_value = "auto"
    )]
    pub offset_days: OffsetSpec,
}

/// `--format gpx` and friends, validated while parsing.
fn parse_format(text: &str) -> Result<ExportFormat, String> {
    ExportFormat::parse(text)
        .ok_or_else(|| format!("{text:?} is not a format; choose gpx, kml, csv, nmea or json"))
}

/// `--max-photo-edge`: a positive long-edge limit in pixels.
///
/// Zero is a usage error rather than "no limit": a user who types it meant a
/// number, and silently embedding full-size photos would hide the typo.
fn parse_photo_edge(text: &str) -> Result<u32, String> {
    let pixels = text
        .parse::<u32>()
        .map_err(|_| format!("{text:?} is not a pixel count"))?;
    if pixels == 0 {
        return Err(String::from(
            "--max-photo-edge must be positive; it is a long-edge limit in pixels",
        ));
    }
    Ok(pixels)
}

/// `--icons`: a positive long-edge limit for an `icon/` thumbnail, in pixels.
fn parse_positive_pixels(text: &str) -> Result<u32, String> {
    let pixels = text
        .parse::<u32>()
        .map_err(|_| format!("{text:?} is not a pixel count"))?;
    if pixels == 0 {
        return Err(String::from(
            "--icons must be positive; it is a thumbnail long-edge limit in pixels",
        ));
    }
    Ok(pixels)
}

/// `--group-photo-distance`: a positive distance in metres.
///
/// Zero would be the configuration that cannot group anything meaningful (every
/// two photos are more than zero apart), so it is a usage error rather than a
/// silent "off".
fn parse_positive_distance(text: &str) -> Result<f64, String> {
    let metres = text
        .parse::<f64>()
        .map_err(|_| format!("{text:?} is not a distance in metres"))?;
    if !metres.is_finite() || metres <= 0.0 {
        return Err(format!(
            "--group-photo-distance must be a positive number of metres, got {text:?}"
        ));
    }
    Ok(metres)
}

/// `--simplify`: a stride of at least one point.
///
/// Zero would keep no points at all and leave a GPX with a header and an empty
/// `<trkseg>`; one already means "keep every point", so the two are not the same
/// request and only the latter is valid.
fn parse_stride(text: &str) -> Result<usize, String> {
    let stride = text
        .parse::<usize>()
        .map_err(|_| format!("{text:?} is not a point count"))?;
    if stride == 0 {
        return Err(String::from(
            "--simplify must be at least 1; 1 keeps every point",
        ));
    }
    Ok(stride)
}

/// `--length` for `fw dump`: positive, even (16-bit BootROM reads), and within
/// the 32-bit BootROM address space from [`BASE_ADDR_FIRMWARE`].
fn parse_dump_length(text: &str) -> Result<usize, String> {
    let length = text
        .parse::<usize>()
        .map_err(|_| format!("{text:?} is not a valid byte length"))?;
    if length == 0 {
        return Err(String::from(
            "--length must be positive; a firmware image is about 400 KiB",
        ));
    }
    if !length.is_multiple_of(2) {
        return Err(format!(
            "--length {length} is odd; the BootROM reads 16-bit units"
        ));
    }
    if u32::try_from(length)
        .ok()
        .and_then(|bytes| BASE_ADDR_FIRMWARE.checked_add(bytes))
        .is_none()
    {
        return Err(format!(
            "--length {length} overflows the 32-bit BootROM address space from 0x{BASE_ADDR_FIRMWARE:08X}"
        ));
    }
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_subcommand_parses() {
        for args in [
            vec!["m241", "device", "ports"],
            vec!["m241", "device", "info"],
            vec!["m241", "device", "doctor"],
            vec!["m241", "fw", "dump", "-o", "stock.bin"],
            vec!["m241", "fw", "patch", "stock.bin", "--dry-run"],
            vec![
                "m241",
                "fw",
                "flash",
                "image.bin",
                "--backup",
                "backup.bin",
                "--dry-run",
            ],
            vec!["m241", "log", "info", "track.bin"],
            vec!["m241", "log", "download", "-o", "track.bin"],
            vec!["m241", "log", "read", "track.bin"],
            vec![
                "m241",
                "log",
                "edit",
                "track.bin",
                "--split-at",
                "2",
                "-o",
                "a.gpx",
            ],
            vec!["m241", "log", "erase", "-o", "track.bin"],
            vec!["m241", "log", "geotag", "track.bin", "photo.jpg"],
            vec!["m241", "log", "kmz", "track.bin", "-o", "track.kmz"],
            vec!["m241", "nmea", "repair"],
            vec!["m241", "nmea", "proxy"],
        ] {
            Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{args:?} failed: {e}"));
        }
    }

    #[test]
    fn log_read_defaults_are_the_documented_ones() {
        // The defaults are what clap fills in, and there is deliberately no
        // `Default` impl for this struct: one that said `Days(0)` while clap
        // said `Auto` would make a hand-built test exercise a different command
        // line from the one a user runs.
        let cli = Cli::try_parse_from(["m241", "log", "read", "track.bin"]).expect("read defaults");
        let Command::Log {
            command: LogCommand::Read(options),
        } = cli.command
        else {
            panic!("expected log read");
        };
        assert_eq!(options.file, PathBuf::from("track.bin"));
        assert!(!options.nmea);
        assert!(!options.gpx);
        assert!(!options.kml);
        assert!(!options.kmz);
        assert_eq!(options.format, ExportFormat::Gpx);
        assert!(!options.csv_report);
        assert!(!options.html);
        assert!(!options.rtf);
        assert_eq!(options.coord_format, CoordFormatArg::Decimal);
        assert_eq!(options.simplify, None);
        assert_eq!(options.cache, None);
        assert_eq!(options.output, None);
        assert!(
            matches!(options.utc_offset_days, OffsetSpec::Auto),
            "the documented --utc-offset-days default is `auto`, got {:?}",
            options.utc_offset_days
        );
    }

    #[test]
    fn non_destructive_subcommand_flags_parse_with_documented_defaults() {
        let cli = Cli::try_parse_from(["m241", "device", "doctor"]).expect("doctor defaults");
        let Command::Device {
            command: DeviceCommand::Doctor(doctor),
        } = cli.command
        else {
            panic!("expected device doctor");
        };
        assert_eq!(doctor.port, None);
        assert_eq!(doctor.from_drop, None);
        assert_eq!(doctor.extract_to, None);
        assert!(!doctor.force);
        assert!(!doctor.json);

        let err = Cli::try_parse_from(["m241", "device", "doctor", "--extract-to", "vendor"])
            .expect_err("--extract-to requires --from-drop");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);

        // S8: the documented combinations, pinned both ways. `--force` might look
        // as if it belonged to `--extract-to` alone, but the reference does not
        // say so; giving it `requires = "extract_to"` would break a script that
        // passes `--force` to every command, and giving `--from-drop` a
        // `requires = "extract_to"` would break a plain read-only inventory.
        Cli::try_parse_from(["m241", "device", "doctor", "--force"])
            .expect("--force on its own is an accepted no-op");
        Cli::try_parse_from(["m241", "device", "doctor", "--from-drop", "drop"])
            .expect("--from-drop alone is the read-only inventory");
        Cli::try_parse_from(["m241", "device", "doctor", "--from-drop", "drop", "--force"])
            .expect("--force with --from-drop but no extraction is still valid");
        Cli::try_parse_from([
            "m241",
            "device",
            "doctor",
            "--from-drop",
            "drop",
            "--extract-to",
            "vendor",
            "--force",
            "--json",
        ])
        .expect("the documented extraction command line");

        let cli = Cli::try_parse_from(["m241", "device", "doctor", "--force"])
            .expect("--force alone parses");
        let Command::Device {
            command: DeviceCommand::Doctor(doctor),
        } = cli.command
        else {
            panic!("expected device doctor");
        };
        assert!(doctor.force, "the flag reaches the handler");

        let cli =
            Cli::try_parse_from(["m241", "log", "geotag", "track.bin", "a.jpg", "photos_dir"])
                .expect("log geotag defaults");
        let Command::Log {
            command: LogCommand::Geotag(geotag),
        } = cli.command
        else {
            panic!("expected log geotag");
        };
        assert_eq!(geotag.log, PathBuf::from("track.bin"));
        assert_eq!(
            geotag.photos,
            vec![PathBuf::from("a.jpg"), PathBuf::from("photos_dir")]
        );
        assert_eq!(
            geotag.max_gap,
            m241_core::log::geotag::DEFAULT_MAX_GAP_SECONDS
        );
        assert_eq!(geotag.utc_offset_days, OffsetSpec::Auto);
        assert_eq!(geotag.tz_offset_minutes, 0);
        assert_eq!(geotag.photo_time_shift().total_seconds(), Some(0));
        assert_eq!(geotag.scope, ShiftScopeArg::All);
        assert!(geotag.photo.is_empty());
        assert_eq!(geotag.camera_make, None);
        assert_eq!(geotag.camera_model, None);
        assert!(!geotag.dry_run);
        assert!(!geotag.json);

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--max-gap",
            "120",
            "--utc-offset-days",
            "7168",
            "--tz-offset-minutes",
            "-300",
            "--dry-run",
            "--json",
        ])
        .expect("log geotag custom flags");
        let Command::Log {
            command: LogCommand::Geotag(geotag),
        } = cli.command
        else {
            panic!("expected log geotag");
        };
        assert_eq!(geotag.max_gap, 120);
        assert_eq!(geotag.utc_offset_days, OffsetSpec::Days(7_168));
        assert_eq!(geotag.tz_offset_minutes, -300);
        assert!(geotag.dry_run);
        assert!(geotag.json);

        let cli = Cli::try_parse_from(["m241", "nmea", "proxy"]).expect("nmea proxy defaults");
        let Command::Nmea {
            command: NmeaCommand::Proxy(proxy),
        } = cli.command
        else {
            panic!("expected nmea proxy");
        };
        assert_eq!(proxy.port, "auto");
        assert_eq!(proxy.baud, m241_core::protocol::pmtk::NMEA_BAUD);
        assert_eq!(proxy.offset_days, OffsetSpec::Auto);
        assert!(!proxy.stdout);
        assert_eq!(proxy.bind, None);
        assert!(!proxy.allow_non_loopback);
        assert_eq!(proxy.max_lines, None);
    }

    #[test]
    fn geotag_shift_flags_add_up_and_accept_negative_values() {
        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--shift-days",
            "1",
            "--shift-hours",
            "-2",
            "--shift-minutes",
            "-3",
            "--shift-seconds",
            "30",
            // Not a photo-clock shift, so it may be given with the four above.
            "--tz-offset-minutes",
            "540",
        ])
        .expect("the documented shift command line");
        let Command::Log {
            command: LogCommand::Geotag(geotag),
        } = cli.command
        else {
            panic!("expected log geotag");
        };
        assert_eq!(geotag.shift_days, 1);
        assert_eq!(geotag.shift_hours, -2);
        assert_eq!(geotag.shift_minutes, -3);
        assert_eq!(geotag.shift_seconds, 30);
        assert_eq!(
            geotag.photo_time_shift().total_seconds(),
            Some(86_400 - 7_200 - 180 + 30)
        );

        // `--shift-seconds` alone is the bulk spelling: negative values are
        // accepted, which needs `allow_hyphen_values` to be read as values.
        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--shift-seconds",
            "-90",
        ])
        .expect("a negative bulk shift parses");
        let Command::Log {
            command: LogCommand::Geotag(geotag),
        } = cli.command
        else {
            panic!("expected log geotag");
        };
        assert_eq!(geotag.photo_time_shift().total_seconds(), Some(-90));
    }

    #[test]
    fn geotag_selected_scope_needs_at_least_one_photo_flag() {
        let err = Cli::try_parse_from([
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--scope",
            "selected",
        ])
        .expect_err("--scope selected without --photo must be a usage error");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--scope",
            "selected",
            "--photo",
            "a.jpg",
            "--photo",
            "b.jpg",
        ])
        .expect("one --photo per selected photo");
        let Command::Log {
            command: LogCommand::Geotag(geotag),
        } = cli.command
        else {
            panic!("expected log geotag");
        };
        assert_eq!(geotag.scope, ShiftScopeArg::Selected);
        assert_eq!(
            geotag.photo,
            vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")]
        );
        assert_eq!(
            geotag.photo_shift_scope(),
            PhotoShiftScope::SelectedPhotos(vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg"),])
        );
    }

    #[test]
    fn geotag_by_camera_scope_needs_both_camera_tags() {
        for missing in [None, Some("--camera-make"), Some("--camera-model")] {
            let mut args = vec![
                "m241",
                "log",
                "geotag",
                "track.bin",
                "a.jpg",
                "--scope",
                "by-camera",
            ];
            match missing {
                None => {}
                Some(flag) => args.extend([flag, "HOLUX"]),
            }
            let err = Cli::try_parse_from(&args).expect_err("by-camera needs both tags");
            assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
        }

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--scope",
            "by-camera",
            "--camera-make",
            "HOLUX",
            "--camera-model",
            "M-241",
        ])
        .expect("a camera named completely");
        let Command::Log {
            command: LogCommand::Geotag(geotag),
        } = cli.command
        else {
            panic!("expected log geotag");
        };
        assert_eq!(
            geotag.photo_shift_scope(),
            PhotoShiftScope::ByCamera(CameraModel {
                make: Some(String::from("HOLUX")),
                model: Some(String::from("M-241")),
            })
        );
    }

    #[test]
    fn every_scope_is_spelled_the_same_way_wherever_it_is_written() {
        for scope in [
            ShiftScopeArg::All,
            ShiftScopeArg::Selected,
            ShiftScopeArg::ByCamera,
        ] {
            let possible =
                clap::ValueEnum::to_possible_value(&scope).expect("every scope has a spelling");
            assert_eq!(scope.label(), possible.get_name(), "{scope:?}");
        }
        // `required_if_eq` is built from these constants, so the assertion ties
        // the parse-time requirement to the spelling this test just checked.
        assert_eq!(ShiftScopeArg::Selected.label(), SCOPE_SELECTED);
        assert_eq!(ShiftScopeArg::ByCamera.label(), SCOPE_BY_CAMERA);
    }

    #[test]
    fn a_usage_error_is_exit_code_two() {
        let err = Cli::try_parse_from(["m241", "device", "blorp"])
            .expect_err("an unknown verb must be a usage error");
        assert!(err.use_stderr(), "usage errors go to stderr");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
    }

    #[test]
    fn help_and_version_stay_exit_code_zero() {
        for args in [vec!["m241", "--help"], vec!["m241", "--version"]] {
            let err = Cli::try_parse_from(&args).expect_err("clap short-circuits these");
            assert!(!err.use_stderr(), "{args:?} must print to stdout");
            assert_eq!(crate::exit::exit_code_for_parse_error(&err), 0);
        }
    }

    #[test]
    fn verbose_is_global_and_defaults_to_off() {
        let cli = Cli::try_parse_from(["m241", "device", "ports"]).expect("parses");
        assert!(!cli.verbose);
        let cli = Cli::try_parse_from(["m241", "--verbose", "device", "ports"]).expect("parses");
        assert!(cli.verbose);
        // Clap's `global` also accepts the flag after the subcommand.
        let cli = Cli::try_parse_from(["m241", "device", "ports", "--verbose"]).expect("parses");
        assert!(cli.verbose);
    }

    #[test]
    fn fw_flash_parses_the_documented_flags_and_defaults() {
        let cli = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "image.bin",
            "--backup",
            "backup.bin",
            "--dry-run",
        ])
        .expect("the documented dry-run command line");
        let Command::Fw {
            command: FwCommand::Flash(flash),
        } = cli.command
        else {
            panic!("expected fw flash");
        };
        assert_eq!(flash.image, PathBuf::from("image.bin"));
        assert_eq!(flash.backup, PathBuf::from("backup.bin"));
        assert_eq!(flash.da, None, "a dry run needs no DA file");
        assert!(flash.dry_run);
        assert!(!flash.recover);
        assert!(!flash.allow_vendor);
        assert!(!flash.allow_unverified);
        assert!(!flash.yes);
        assert!(!flash.assume_brom);
        assert_eq!(flash.port, "auto");
        assert!(!flash.json);

        let cli = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "image.bin",
            "--backup",
            "backup.bin",
            "--da",
            "DA_v3.8.4.bin",
            "--recover",
            "--yes",
            "--assume-brom",
            "--port",
            "COM3",
            "--json",
        ])
        .expect("the documented real-write command line");
        let Command::Fw {
            command: FwCommand::Flash(flash),
        } = cli.command
        else {
            panic!("expected fw flash");
        };
        assert!(!flash.dry_run);
        assert!(flash.recover);
        assert!(!flash.allow_vendor);
        assert!(!flash.allow_unverified);
        assert_eq!(
            flash.da,
            Some(PathBuf::from("DA_v3.8.4.bin")),
            "a real write needs the vendor DA"
        );
        assert!(flash.yes);
        assert!(flash.assume_brom);
        assert_eq!(flash.port, "COM3");
        assert!(flash.json);
    }

    #[test]
    fn fw_da_restart_parses_the_port_and_takes_no_yes() {
        let cli = Cli::try_parse_from(["m241", "fw", "da-restart"]).expect("parses");
        let Command::Fw {
            command: FwCommand::DaRestart(options),
        } = cli.command
        else {
            panic!("expected fw da-restart");
        };
        assert_eq!(options.port, "auto", "the documented default");

        let cli = Cli::try_parse_from(["m241", "fw", "da-restart", "--port", "COM3"])
            .expect("a resolved port parses");
        let Command::Fw {
            command: FwCommand::DaRestart(options),
        } = cli.command
        else {
            panic!("expected fw da-restart");
        };
        assert_eq!(options.port, "COM3");

        // `0xD9` restarts the chip and writes no flash, so it is not a
        // write-capable run and must not offer the confirmation flag.
        let err = Cli::try_parse_from(["m241", "fw", "da-restart", "--yes"])
            .expect_err("--yes is not part of da-restart");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn fw_flash_without_a_da_is_a_usage_error_unless_dry_run() {
        // The DA is loaded into the chip's RAM before a real write, so the
        // grammar asks for it up front rather than opening a port and then
        // failing with "no DA". A dry run touches no device and needs none.
        let err = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "image.bin",
            "--backup",
            "backup.bin",
            "--yes",
        ])
        .expect_err("no --da");
        assert!(err.use_stderr(), "got {err}");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
        assert!(err.to_string().contains("--da"), "got {err}");

        Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "image.bin",
            "--backup",
            "backup.bin",
            "--dry-run",
        ])
        .expect("a dry run needs no --da");
    }

    #[test]
    fn fw_flash_no_longer_accepts_allow_cross_model() {
        // The vendor/cross-model route was removed (`AGENTS.md` §2.3). If the
        // flag is put back without the rule that made it reachable, this fails
        // before a user can believe the bypass exists again.
        let err = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "image.bin",
            "--backup",
            "backup.bin",
            "--allow-cross-model",
        ])
        .expect_err("--allow-cross-model must be an unknown argument");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        assert!(
            err.to_string().contains("--allow-cross-model"),
            "the usage error must name the removed flag: {err}"
        );
    }

    #[test]
    fn fw_flash_allow_vendor_parses_and_conflicts_with_recover() {
        let cli = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "vendor.bin",
            "--backup",
            "backup.bin",
            "--allow-vendor",
            "--dry-run",
        ])
        .expect("--allow-vendor with a dry run");
        let Command::Fw {
            command: FwCommand::Flash(flash),
        } = cli.command
        else {
            panic!("expected fw flash");
        };
        assert!(flash.allow_vendor);

        let err = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "vendor.bin",
            "--backup",
            "backup.bin",
            "--allow-vendor",
            "--recover",
        ])
        .expect_err("--allow-vendor and --recover must conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn fw_flash_allow_unverified_parses_and_conflicts_with_recover_and_vendor() {
        let cli = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "custom.bin",
            "--backup",
            "backup.bin",
            "--allow-unverified",
            "--dry-run",
        ])
        .expect("--allow-unverified with a dry run");
        let Command::Fw {
            command: FwCommand::Flash(flash),
        } = cli.command
        else {
            panic!("expected fw flash");
        };
        assert!(flash.allow_unverified);
        assert!(!flash.allow_vendor);

        for conflicting in ["--recover", "--allow-vendor"] {
            let err = Cli::try_parse_from([
                "m241",
                "fw",
                "flash",
                "custom.bin",
                "--backup",
                "backup.bin",
                "--allow-unverified",
                conflicting,
            ])
            .expect_err("--allow-unverified must conflict with other mode flags");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn fw_flash_recover_conflicts_with_dry_run() {
        // `--recover` is a write-capable mode; a dry run cannot preview it
        // because the normal plan would not skip `verify_device`.
        let err = Cli::try_parse_from([
            "m241",
            "fw",
            "flash",
            "image.bin",
            "--backup",
            "backup.bin",
            "--dry-run",
            "--recover",
        ])
        .expect_err("--recover and --dry-run must conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn fw_flash_without_a_backup_is_a_usage_error() {
        // `AGENTS.md` §2.3: no write is planned without the user's own dump, so
        // a command line that names no backup is a usage error (exit 2), not a
        // runtime refusal after the files are read.
        let err =
            Cli::try_parse_from(["m241", "fw", "flash", "image.bin"]).expect_err("no --backup");
        assert!(err.use_stderr(), "got {err}");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
        assert!(err.to_string().contains("--backup"), "got {err}");
    }

    #[test]
    fn log_erase_needs_a_backup_path_and_parses_its_flags() {
        let err = Cli::try_parse_from(["m241", "log", "erase"])
            .expect_err("an erase must say where the backup goes");
        assert!(err.use_stderr());
        assert!(err.to_string().contains("--output"), "got {err}");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);

        let cli = Cli::try_parse_from(["m241", "log", "erase", "-o", "track.bin"])
            .expect("the documented invocation parses");
        let Command::Log {
            command: LogCommand::Erase(options),
        } = cli.command
        else {
            panic!("expected log erase");
        };
        assert_eq!(options.port, "auto");
        assert_eq!(options.output, PathBuf::from("track.bin"));
        assert!(!options.force);
        assert!(!options.yes);
        assert!(!options.json);

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "erase",
            "--port",
            "COM3",
            "-o",
            "backup.bin",
            "--force",
            "--yes",
            "--json",
        ])
        .expect("every erase flag parses");
        let Command::Log {
            command: LogCommand::Erase(options),
        } = cli.command
        else {
            panic!("expected log erase");
        };
        assert_eq!(options.port, "COM3");
        assert_eq!(options.output, PathBuf::from("backup.bin"));
        assert!(options.force);
        assert!(options.yes);
        assert!(options.json);
    }

    #[test]
    fn a_patch_run_without_dry_run_needs_an_output() {
        let err = Cli::try_parse_from(["m241", "fw", "patch", "stock.bin"])
            .expect_err("a real run must say where to write");
        assert!(err.use_stderr());
        assert!(err.to_string().contains("--output"), "got {err}");
        assert!(
            Cli::try_parse_from(["m241", "fw", "patch", "stock.bin", "--dry-run"]).is_ok(),
            "a dry run writes nothing and needs no destination"
        );
    }

    #[test]
    fn an_unknown_format_is_a_usage_error() {
        let err = Cli::try_parse_from(["m241", "log", "read", "track.bin", "--format", "yaml"])
            .expect_err("yaml is not one of the five formats");
        assert!(err.use_stderr());
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
    }

    #[test]
    fn the_offset_flag_takes_a_number_or_auto() {
        let cli = Cli::try_parse_from(["m241", "log", "read", "track.bin"]).expect("parses");
        let Command::Log {
            command: LogCommand::Read(options),
        } = cli.command
        else {
            panic!("expected log read");
        };
        assert_eq!(options.utc_offset_days, OffsetSpec::Auto);
        assert_eq!(options.format, ExportFormat::Gpx);

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "read",
            "track.bin",
            "--utc-offset-days",
            "-7168",
            "--format",
            "csv",
        ])
        .expect("parses");
        let Command::Log {
            command: LogCommand::Read(options),
        } = cli.command
        else {
            panic!("expected log read");
        };
        assert_eq!(options.utc_offset_days, OffsetSpec::Days(-7_168));
        assert_eq!(options.format, ExportFormat::Csv);

        let err = Cli::try_parse_from([
            "m241",
            "log",
            "read",
            "track.bin",
            "--utc-offset-days",
            "yesterday",
        ])
        .expect_err("not a number and not auto");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
    }

    #[test]
    fn log_kmz_parses_its_documented_flags_and_defaults() {
        let cli = Cli::try_parse_from(["m241", "log", "kmz", "track.bin", "-o", "track.kmz"])
            .expect("log kmz without photos");
        let Command::Log {
            command: LogCommand::Kmz(kmz),
        } = cli.command
        else {
            panic!("expected log kmz");
        };
        assert_eq!(kmz.log, PathBuf::from("track.bin"));
        assert!(kmz.photos.is_empty(), "the photos are optional");
        assert_eq!(kmz.output, PathBuf::from("track.kmz"));
        assert_eq!(
            kmz.max_photo_edge, None,
            "no limit embeds the bytes as they are"
        );
        assert_eq!(kmz.max_gap, m241_core::log::geotag::DEFAULT_MAX_GAP_SECONDS);
        assert_eq!(kmz.utc_offset_days, OffsetSpec::Auto);
        assert_eq!(
            kmz.tz_offset_minutes, 0,
            "the camera clock is UTC unless the user says otherwise"
        );

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "kmz",
            "track.bin",
            "photos",
            "a.jpg",
            "-o",
            "track.kmz",
            "--max-photo-edge",
            "1600",
            "--max-gap",
            "120",
            "--utc-offset-days",
            "7168",
            "--tz-offset-minutes",
            "540",
        ])
        .expect("log kmz with every flag");
        let Command::Log {
            command: LogCommand::Kmz(kmz),
        } = cli.command
        else {
            panic!("expected log kmz");
        };
        assert_eq!(
            kmz.photos,
            vec![PathBuf::from("photos"), PathBuf::from("a.jpg")]
        );
        assert_eq!(kmz.max_photo_edge, Some(1600));
        assert_eq!(kmz.max_gap, 120);
        assert_eq!(kmz.utc_offset_days, OffsetSpec::Days(7_168));
        assert_eq!(kmz.tz_offset_minutes, 540);

        let err = Cli::try_parse_from([
            "m241",
            "log",
            "kmz",
            "track.bin",
            "-o",
            "track.kmz",
            "--max-photo-edge",
            "0",
        ])
        .expect_err("zero is not a limit");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
    }

    #[test]
    fn log_edit_requires_exactly_one_operation() {
        // None: the group is required. Two: they conflict. One: it parses, and
        // each operation carries its own arguments.
        let err = Cli::try_parse_from(["m241", "log", "edit", "track.bin", "-o", "out.gpx"])
            .expect_err("no operation");
        assert!(err.use_stderr(), "got {err}");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);

        let err = Cli::try_parse_from([
            "m241",
            "log",
            "edit",
            "track.bin",
            "--split-at",
            "2",
            "--delete",
            "1",
            "-o",
            "out.gpx",
        ])
        .expect_err("two operations");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert_eq!(
            crate::exit::exit_code_for_parse_error(&err),
            2,
            "two operations are a usage error"
        );

        // `log edit` works on the timestamps as recorded, so the timer flags
        // `log read` has are not silently accepted here.
        let err = Cli::try_parse_from([
            "m241",
            "log",
            "edit",
            "track.bin",
            "--split-at",
            "2",
            "--utc-offset-days",
            "-7168",
            "-o",
            "out.gpx",
        ])
        .expect_err("edit has no --utc-offset-days");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);

        // `-o` is required: a split writes two files, so there is no default.
        let err = Cli::try_parse_from(["m241", "log", "edit", "track.bin", "--split-at", "2"])
            .expect_err("edit without -o");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
        let err =
            Cli::try_parse_from(["m241", "log", "kmz", "track.bin"]).expect_err("kmz without -o");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "edit",
            "track.bin",
            "--split-at",
            "2",
            "-o",
            "out.gpx",
        ])
        .expect("split");
        let Command::Log {
            command: LogCommand::Edit(edit),
        } = cli.command
        else {
            panic!("expected log edit");
        };
        assert_eq!(edit.log, PathBuf::from("track.bin"));
        assert_eq!(edit.split_at, Some(2));
        assert!(edit.merge.is_empty());
        assert!(edit.delete.is_empty());
        assert_eq!(edit.format, ExportFormat::Gpx);
        assert_eq!(edit.output, PathBuf::from("out.gpx"));

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "edit",
            "track.bin",
            "--merge",
            "a.bin",
            "--merge",
            "b.bin",
            "--format",
            "csv",
            "-o",
            "out.csv",
        ])
        .expect("merge");
        let Command::Log {
            command: LogCommand::Edit(edit),
        } = cli.command
        else {
            panic!("expected log edit");
        };
        assert_eq!(
            edit.merge,
            vec![PathBuf::from("a.bin"), PathBuf::from("b.bin")]
        );
        assert_eq!(edit.format, ExportFormat::Csv);

        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "edit",
            "track.bin",
            "--delete",
            "3,5,9",
            "-o",
            "out.csv",
        ])
        .expect("delete");
        let Command::Log {
            command: LogCommand::Edit(edit),
        } = cli.command
        else {
            panic!("expected log edit");
        };
        assert_eq!(edit.delete, vec![3, 5, 9]);
    }

    #[test]
    fn invalid_dump_lengths_are_usage_errors() {
        for bad in ["0", "4001", "4294967294"] {
            let err =
                Cli::try_parse_from(["m241", "fw", "dump", "-o", "stock.bin", "--length", bad])
                    .expect_err("invalid --length must fail during argument parsing");
            assert!(err.use_stderr(), "length {bad}: {err}");
            assert_eq!(
                crate::exit::exit_code_for_parse_error(&err),
                2,
                "length {bad}: {err}"
            );
        }

        let cli = Cli::try_parse_from([
            "m241",
            "fw",
            "dump",
            "-o",
            "stock.bin",
            "--length",
            "406312",
        ])
        .expect("V1.12 length parses");
        let Command::Fw {
            command: FwCommand::Dump(options),
        } = cli.command
        else {
            panic!("expected fw dump");
        };
        assert_eq!(options.length, 406_312);
    }

    #[test]
    fn log_read_accepts_an_nmea_capture() {
        let cli = Cli::try_parse_from(["m241", "log", "read", "capture.nmea", "--nmea"])
            .expect("--nmea parses");
        let Command::Log {
            command: LogCommand::Read(options),
        } = cli.command
        else {
            panic!("expected log read");
        };
        assert!(options.nmea);
        assert_eq!(options.file, PathBuf::from("capture.nmea"));
        assert_eq!(options.format, ExportFormat::Gpx);
        assert_eq!(options.output, None);

        let cli = Cli::try_parse_from(["m241", "log", "read", "track.bin"])
            .expect("a dump is still the default");
        let Command::Log {
            command: LogCommand::Read(options),
        } = cli.command
        else {
            panic!("expected log read");
        };
        assert!(!options.nmea);
    }

    #[test]
    fn log_project_save_and_load_parse_their_documented_arguments() {
        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "project",
            "save",
            "trip.json",
            "track.bin",
            "track.kmz",
            "--kmz",
            "--photos",
            "photos",
            "--utc-offset-days",
            "-7168",
        ])
        .expect("project save parses");
        let Command::Log {
            command: LogCommand::Project { command },
        } = cli.command
        else {
            panic!("expected log project");
        };
        let LogProjectCommand::Save(options) = command else {
            panic!("expected project save");
        };
        assert_eq!(options.log, PathBuf::from("track.bin"));
        assert_eq!(options.output, PathBuf::from("track.kmz"));
        assert!(options.kmz);
        assert!(!options.nmea);
        assert_eq!(options.photos, Some(PathBuf::from("photos")));
        assert_eq!(options.utc_offset_days, -7168);

        // The documented way to store an NMEA capture is the same command with
        // `--nmea`; `load` reads it back with `log read --nmea`.
        let cli = Cli::try_parse_from([
            "m241",
            "log",
            "project",
            "save",
            "trip.json",
            "capture.nmea",
            "track.gpx",
            "--nmea",
        ])
        .expect("project save --nmea parses");
        let Command::Log {
            command: LogCommand::Project { command },
        } = cli.command
        else {
            panic!("expected log project");
        };
        let LogProjectCommand::Save(options) = command else {
            panic!("expected project save");
        };
        assert!(options.nmea);
        assert_eq!(options.log, PathBuf::from("capture.nmea"));

        // kmz reads a raw dump, so the two input switches cannot both be given.
        let err = Cli::try_parse_from([
            "m241",
            "log",
            "project",
            "save",
            "trip.json",
            "track.bin",
            "track.kmz",
            "--kmz",
            "--photos",
            "photos",
            "--nmea",
        ])
        .expect_err("--nmea conflicts with --kmz");
        assert!(
            format!("{err}").contains("cannot be used with"),
            "got {err}"
        );

        let cli = Cli::try_parse_from(["m241", "log", "project", "load", "trip.json"])
            .expect("project load parses");
        let Command::Log {
            command: LogCommand::Project { command },
        } = cli.command
        else {
            panic!("expected log project");
        };
        let LogProjectCommand::Load(options) = command else {
            panic!("expected project load");
        };
        assert_eq!(options.project, PathBuf::from("trip.json"));
    }

    /// Parse `args` and return the `log read` options.
    fn parse_read(args: &[&str]) -> LogReadOptions {
        let cli = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?} failed: {e}"));
        let Command::Log {
            command: LogCommand::Read(options),
        } = cli.command
        else {
            panic!("expected log read for {args:?}");
        };
        options
    }

    /// Parse `args` and return the `log geotag` options.
    fn parse_geotag(args: &[&str]) -> LogGeotagOptions {
        let cli = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?} failed: {e}"));
        let Command::Log {
            command: LogCommand::Geotag(options),
        } = cli.command
        else {
            panic!("expected log geotag for {args:?}");
        };
        options
    }

    /// Parse `args` and return the `log kmz` options.
    fn parse_kmz(args: &[&str]) -> LogKmzOptions {
        let cli = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?} failed: {e}"));
        let Command::Log {
            command: LogCommand::Kmz(options),
        } = cli.command
        else {
            panic!("expected log kmz for {args:?}");
        };
        options
    }

    #[test]
    fn log_read_defaults_and_the_new_input_and_output_flags_parse() {
        let options = parse_read(&["m241", "log", "read", "track.bin"]);
        assert!(!options.nmea);
        assert!(!options.gpx);
        assert!(!options.kml);
        assert!(!options.kmz);
        assert!(!options.csv_report);
        assert!(!options.html);
        assert!(!options.rtf);
        assert_eq!(options.coord_format, CoordFormatArg::Decimal);
        assert_eq!(options.simplify, None);
        assert_eq!(options.cache, None);
        assert_eq!(options.format, ExportFormat::Gpx);

        let options = parse_read(&["m241", "log", "read", "track.gpx", "--gpx"]);
        assert!(options.gpx);
        assert!(!options.nmea);

        let options = parse_read(&["m241", "log", "read", "track.kml", "--kml"]);
        assert!(options.kml);
        assert!(!options.kmz);

        let options = parse_read(&["m241", "log", "read", "track.kmz", "--kmz"]);
        assert!(options.kmz);
        assert!(!options.kml);

        let options = parse_read(&["m241", "log", "read", "track.bin", "--html"]);
        assert!(options.html);
        assert!(!options.rtf);

        let options = parse_read(&["m241", "log", "read", "track.bin", "--rtf"]);
        assert!(options.rtf);
        assert!(!options.html);

        let options = parse_read(&[
            "m241",
            "log",
            "read",
            "track.bin",
            "--format",
            "json",
            "--coord-format",
            "utm",
            "--simplify",
            "4",
        ]);
        assert_eq!(options.coord_format, CoordFormatArg::Utm);
        assert_eq!(options.simplify, Some(4));

        let options = parse_read(&[
            "m241",
            "log",
            "read",
            "track.bin",
            "--csv-report",
            "--cache",
            "track.cache.json",
        ]);
        assert!(options.csv_report);
        assert_eq!(options.cache, Some(PathBuf::from("track.cache.json")));

        // The input kinds are one choice, and so are the point CSV, the HTML
        // snapshot and the RTF report.
        for args in [
            vec!["m241", "log", "read", "a", "--gpx", "--nmea"],
            vec!["m241", "log", "read", "a", "--cache", "c.json", "--gpx"],
            vec!["m241", "log", "read", "a", "--kml", "--nmea"],
            vec!["m241", "log", "read", "a", "--kmz", "--gpx"],
            vec!["m241", "log", "read", "a", "--kml", "--kmz"],
            vec!["m241", "log", "read", "a", "--kml", "--cache", "c.json"],
            vec![
                "m241",
                "log",
                "read",
                "a",
                "--csv-report",
                "--format",
                "csv",
            ],
            vec!["m241", "log", "read", "a", "--html", "--format", "csv"],
            vec!["m241", "log", "read", "a", "--rtf", "--csv-report"],
            vec!["m241", "log", "read", "a", "--html", "--rtf"],
        ] {
            let err = Cli::try_parse_from(&args).expect_err("the flags conflict");
            assert_eq!(
                crate::exit::exit_code_for_parse_error(&err),
                2,
                "{args:?} must be a usage error: {err}"
            );
        }
    }

    #[test]
    fn a_zero_simplify_stride_is_a_usage_error() {
        // 1 is "keep every point"; 0 would keep none, which is not the same
        // request and would write an empty track.
        let err = Cli::try_parse_from(["m241", "log", "read", "a", "--simplify", "0"])
            .expect_err("a zero stride is invalid");
        assert!(format!("{err}").contains("at least 1"), "got {err}");
        Cli::try_parse_from(["m241", "log", "read", "a", "--simplify", "1"])
            .expect("1 keeps every point");
    }

    #[test]
    fn log_info_accepts_the_coordinate_format_and_defaults_to_decimal() {
        let cli = Cli::try_parse_from(["m241", "log", "info", "track.bin"]).expect("info");
        let Command::Log {
            command: LogCommand::Info(options),
        } = cli.command
        else {
            panic!("expected log info");
        };
        assert_eq!(options.coord_format, CoordFormatArg::Decimal);

        let cli = Cli::try_parse_from(["m241", "log", "info", "t.bin", "--coord-format", "dms"])
            .expect("dms parses");
        let Command::Log {
            command: LogCommand::Info(options),
        } = cli.command
        else {
            panic!("expected log info");
        };
        assert_eq!(options.coord_format, CoordFormatArg::Dms);

        let err = Cli::try_parse_from(["m241", "log", "info", "t.bin", "--coord-format", "mgrs"])
            .expect_err("an unknown format is a usage error");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
    }

    #[test]
    fn the_coord_format_labels_are_the_values_clap_accepts() {
        use clap::ValueEnum as _;

        assert_eq!(CoordFormatArg::value_variants().len(), 3);
        for variant in CoordFormatArg::value_variants() {
            let possible = variant.to_possible_value().expect("a possible value");
            assert_eq!(
                possible.get_name(),
                variant.label(),
                "the label and the accepted value must not drift"
            );
        }
        assert_eq!(CoordFormatArg::Decimal.to_core(), CoordFormat::Decimal);
        assert_eq!(CoordFormatArg::Dms.to_core(), CoordFormat::Dms);
        assert_eq!(CoordFormatArg::Utm.to_core(), CoordFormat::Utm);
    }

    #[test]
    fn log_geotag_backup_and_grouping_flags_reach_the_core_options() {
        let options = parse_geotag(&["m241", "log", "geotag", "track.bin", "a.jpg"]);
        assert!(!options.no_backup);
        assert_eq!(options.group_photo_distance, None);
        let core = options.geotag_options();
        assert!(core.keep_backup, "the backup is on by default");
        assert_eq!(core.max_gap_seconds, options.max_gap);
        assert_eq!(core.group_distance_meters, None);

        let options = parse_geotag(&[
            "m241",
            "log",
            "geotag",
            "track.bin",
            "a.jpg",
            "--no-backup",
            "--group-photo-distance",
            "15.5",
        ]);
        assert!(options.no_backup);
        assert_eq!(options.group_photo_distance, Some(15.5));
        let core = options.geotag_options();
        assert!(!core.keep_backup);
        assert_eq!(core.group_distance_meters, Some(15.5));

        for bad in ["0", "-1", "nan", "far"] {
            let err = Cli::try_parse_from([
                "m241",
                "log",
                "geotag",
                "track.bin",
                "a.jpg",
                "--group-photo-distance",
                bad,
            ])
            .expect_err("a non-positive distance is a usage error");
            assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2, "{bad}");
        }
    }

    #[test]
    fn log_kmz_icons_takes_an_optional_long_edge() {
        let options = parse_kmz(&["m241", "log", "kmz", "track.bin", "-o", "track.kmz"]);
        assert_eq!(options.icons, None, "no flag writes no icon/ entries");

        let options = parse_kmz(&[
            "m241",
            "log",
            "kmz",
            "track.bin",
            "-o",
            "track.kmz",
            "--icons",
        ]);
        assert_eq!(options.icons, Some(64), "bare --icons uses 64 px");

        let options = parse_kmz(&[
            "m241",
            "log",
            "kmz",
            "track.bin",
            "-o",
            "track.kmz",
            "--icons",
            "128",
        ]);
        assert_eq!(options.icons, Some(128));

        let err = Cli::try_parse_from([
            "m241",
            "log",
            "kmz",
            "track.bin",
            "-o",
            "track.kmz",
            "--icons",
            "0",
        ])
        .expect_err("a zero thumbnail is invalid");
        assert_eq!(crate::exit::exit_code_for_parse_error(&err), 2);
    }
}
