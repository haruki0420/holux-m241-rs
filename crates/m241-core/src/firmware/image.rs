//! The MTK/Holux firmware header and the GPS epoch constant it carries.
//!
//! The M-241 image is a Thumb binary loaded at `0x0020_0000`. Its first `0x200`
//! bytes are an MTK header block whose layout is identical across V1.12 and
//! V1.13, so one parser covers both. No firmware bytes are ever stored in this
//! crate: every function works on a user-supplied image.

use crate::error::{Error, Result};

/// Unix seconds at the GPS epoch, 1980-01-06 UTC (`0x12D5_3D80`).
pub const GPS_EPOCH_UNIX: u32 = 315_964_800;

/// The value the constant must become to absorb the second rollover.
///
/// `315_964_800 + 619_315_200`, where `619_315_200 = 1024 weeks × 604_800 s`.
pub const GPS_EPOCH_UNIX_WNRO: u32 = 935_280_000;

/// The shift in seconds: exactly one 1024-week cycle.
pub const WNRO_SHIFT_SECONDS: u32 = 619_315_200;

/// Both places the constant appears. Only the second is effective; patching both
/// double-shifts the clock.
pub const EPOCH_CONSTANT_OFFSETS: [usize; 2] = [0x402DC, 0x402F4];

/// The effective occurrence: the one the NMEA and log paths actually read.
pub const EFFECTIVE_EPOCH_OFFSET: usize = 0x402F4;

pub const HEADER_SIZE: usize = 0x200;
pub const FAMILY_OFFSET: usize = 0x90;
pub const FAMILY_SIZE: usize = 0x20;
pub const FW_SIZE_OFFSET: usize = 0xF4;
pub const BUILD_NUMBER_OFFSET: usize = 0x108;
pub const RELEASE_NAME_OFFSET: usize = 0x148;
pub const DEVICE_TYPE_OFFSET: usize = 0x1B0;
pub const DEVICE_TYPE_SIZE: usize = 0x10;

/// The family string every M-241 image carries.
pub const FAMILY: &str = "HOLUX_M-241";

/// A firmware image with its header decoded on demand.
///
/// The bytes are borrowed, not copied: a dump is ~400 KB and is passed around by
/// reference through the CLI, the patch plan and the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareImage<'a> {
    data: &'a [u8],
}

impl<'a> FirmwareImage<'a> {
    /// Wrap an image, checking only that it is long enough to hold a header.
    ///
    /// # Errors
    ///
    /// [`Error::Firmware`] when the buffer is shorter than [`HEADER_SIZE`].
    pub fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() < HEADER_SIZE {
            return Err(Error::Firmware {
                message: format!(
                    "image is {} bytes; a firmware image is at least {HEADER_SIZE}",
                    data.len()
                ),
                offset: None,
            });
        }
        Ok(Self { data })
    }

    /// The raw bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &'a [u8] {
        self.data
    }

    /// Image length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Always false: [`Self::new`] rejects an empty buffer.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// A NUL-trimmed ASCII header field.
    ///
    /// Returns an empty string when the field is not valid UTF-8 rather than
    /// failing: a corrupt header is reported by the caller comparing against
    /// [`FAMILY`], and an error here would hide which field was wrong.
    #[must_use]
    pub fn field(&self, offset: usize, size: usize) -> String {
        let end = offset.saturating_add(size).min(self.data.len());
        let slice = self.data.get(offset..end).unwrap_or(&[]);
        let trimmed = slice.split(|b| *b == 0).next().unwrap_or(&[]);
        String::from_utf8_lossy(trimmed).into_owned()
    }

    /// The firmware family string (`HOLUX_M-241` on every known image).
    #[must_use]
    pub fn family(&self) -> String {
        self.field(FAMILY_OFFSET, FAMILY_SIZE)
    }

    /// Whether this looks like an M-241 image at all.
    #[must_use]
    pub fn is_m241(&self) -> bool {
        self.family() == FAMILY
    }

    /// The device type string, e.g. `01017-00E` (V1.12) or `01017-00F` (V1.13).
    #[must_use]
    pub fn device_type(&self) -> String {
        self.field(DEVICE_TYPE_OFFSET, DEVICE_TYPE_SIZE)
    }

    /// The little-endian `u16` build number at `0x108` (51 and 67 on the two
    /// known releases).
    ///
    /// # Errors
    ///
    /// Never: the buffer is at least [`HEADER_SIZE`] long, so the two bytes are
    /// present. Returns `None` only if that invariant is ever broken.
    #[must_use]
    pub fn build_number(&self) -> Option<u16> {
        let bytes = self
            .data
            .get(BUILD_NUMBER_OFFSET..BUILD_NUMBER_OFFSET + 2)?;
        let array: [u8; 2] = bytes.try_into().ok()?;
        Some(u16::from_le_bytes(array))
    }

    /// Read the little-endian `u32` at `offset`, or `None` if it does not fit.
    #[must_use]
    pub fn u32_at(&self, offset: usize) -> Option<u32> {
        let bytes = self.data.get(offset..offset + 4)?;
        let array: [u8; 4] = bytes.try_into().ok()?;
        Some(u32::from_le_bytes(array))
    }

    /// The declared firmware body length at [`FW_SIZE_OFFSET`] (`0xF4`), if present.
    #[must_use]
    pub fn declared_fw_size(&self) -> Option<usize> {
        self.u32_at(FW_SIZE_OFFSET)
            .and_then(|value| usize::try_from(value).ok())
    }

    /// The offsets that still hold the **stock** GPS epoch constant.
    ///
    /// Only occurrences whose value is still [`GPS_EPOCH_UNIX`] are returned, so
    /// a patched image reports none. That is deliberate — the patch enumerates
    /// what it would change — but it means an empty result must not be read as
    /// "this image carries no epoch constant". Use [`Self::effective_epoch`] and
    /// [`Self::is_patched`] to ask what the constant currently is.
    #[must_use]
    pub fn stock_epoch_offsets(&self) -> Vec<usize> {
        EPOCH_CONSTANT_OFFSETS
            .into_iter()
            .filter(|offset| self.u32_at(*offset) == Some(GPS_EPOCH_UNIX))
            .collect()
    }

    /// The effective epoch constant, which is what the WNRO patch rewrites.
    #[must_use]
    pub fn effective_epoch(&self) -> Option<u32> {
        self.u32_at(EFFECTIVE_EPOCH_OFFSET)
    }

    /// Whether the effective constant already carries the WNRO shift.
    #[must_use]
    pub fn is_patched(&self) -> bool {
        self.effective_epoch() == Some(GPS_EPOCH_UNIX_WNRO)
    }
}

/// The GPS epoch a firmware image is currently using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpsEpoch {
    /// The stock 2006 constant: every timestamp is 7168 days in the past.
    Stock,
    /// The constant has been shifted by one rollover.
    Wnro,
    /// Something else, which this crate does not understand.
    Unexpected(u32),
}

impl GpsEpoch {
    /// Classify a raw constant.
    #[must_use]
    pub fn from_constant(value: u32) -> Self {
        match value {
            GPS_EPOCH_UNIX => Self::Stock,
            GPS_EPOCH_UNIX_WNRO => Self::Wnro,
            other => Self::Unexpected(other),
        }
    }
}

/// Length of the little-endian IEEE CRC-32 trailer appended to distributed `.bin` files.
pub const CRC32_TRAILER_LEN: usize = 4;

/// Erased flash trailer found at the tail of hardware dumps (`FF FF FF FF`).
pub const ERASED_TRAILER: [u8; CRC32_TRAILER_LEN] = [0xFF; CRC32_TRAILER_LEN];

/// How a firmware image's trailing 4 bytes relate to its `0xF4` (`FW_SIZE_OFFSET`) declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrailerKind {
    /// `0xF4` declares `body_len >= HEADER_SIZE`, followed by a non-FF 4-byte little-endian
    /// IEEE CRC-32 that verified against `raw[..body_len]`. The trailer is stripped.
    VerifiedCrc32 { body_len: usize, crc32: u32 },
    /// `0xF4` declares `body_len >= HEADER_SIZE`, followed by `FF FF FF FF` (hardware dump).
    /// Kept intact without stripping.
    ErasedDump { body_len: usize },
    /// `0xF4` equals `raw.len()` (already stripped). Kept intact without stripping.
    AlreadyStripped,
    /// Shorter than `HEADER_SIZE`, or `0xF4` does not match `raw.len()` or `raw.len() - 4`.
    NoTrailerDeclaration,
}

/// A firmware image prepared for writing or inspection after trailer handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedPayload<'a> {
    /// The bytes to inspect/write (with verified CRC-32 trailer stripped, if present).
    pub payload: &'a [u8],
    /// How the input's trailer was classified.
    pub trailer: TrailerKind,
}

/// Inspect a firmware image's `0xF4` declared length and trailing 4-byte IEEE CRC-32.
///
/// - When `0xF4` declares `body_len >= HEADER_SIZE` and `raw.len() == body_len + 4`:
///   - If the trailing 4 bytes are `FF FF FF FF`, treats the image as a hardware dump
///     (`TrailerKind::ErasedDump`) and returns `raw` unchanged.
///   - Otherwise, parses the trailing 4 bytes as a little-endian IEEE CRC-32 over
///     `raw[..body_len]`. Returns [`Error::Safety`] on mismatch, or strips the 4-byte trailer
///     and returns `TrailerKind::VerifiedCrc32` on match.
/// - When `0xF4 == raw.len()` (and `>= HEADER_SIZE`), returns `TrailerKind::AlreadyStripped`.
/// - Otherwise returns `TrailerKind::NoTrailerDeclaration` with `raw` unchanged.
///
/// # Errors
///
/// [`Error::Safety`] when the trailing 4 bytes are non-`FF` after a `0xF4` body declaration and
/// do not match the IEEE CRC-32 of the preceding bytes.
pub fn inspect_and_strip_crc32(raw: &[u8]) -> Result<PreparedPayload<'_>> {
    if raw.len() < HEADER_SIZE {
        return Ok(PreparedPayload {
            payload: raw,
            trailer: TrailerKind::NoTrailerDeclaration,
        });
    }
    let image = FirmwareImage::new(raw)?;
    if let Some(body_len) = image.declared_fw_size() {
        if body_len >= HEADER_SIZE && body_len.checked_add(CRC32_TRAILER_LEN) == Some(raw.len()) {
            let (Some(body), Some(tail)) = (raw.get(..body_len), raw.get(body_len..)) else {
                return Ok(PreparedPayload {
                    payload: raw,
                    trailer: TrailerKind::NoTrailerDeclaration,
                });
            };
            if tail == ERASED_TRAILER {
                return Ok(PreparedPayload {
                    payload: raw,
                    trailer: TrailerKind::ErasedDump { body_len },
                });
            }
            let Ok(tail_arr) = <[u8; CRC32_TRAILER_LEN]>::try_from(tail) else {
                return Ok(PreparedPayload {
                    payload: raw,
                    trailer: TrailerKind::NoTrailerDeclaration,
                });
            };
            let expected = u32::from_le_bytes(tail_arr);
            let actual = crate::log::kmz::crc32_ieee(body);
            if expected != actual {
                return Err(Error::Safety {
                    reason: format!(
                        "firmware trailer CRC-32 mismatch at 0x{body_len:X}: file has \
                         0x{expected:08X} ({:02X} {:02X} {:02X} {:02X}), computed 0x{actual:08X}; \
                         refusing corrupted or modified image",
                        tail_arr[0], tail_arr[1], tail_arr[2], tail_arr[3]
                    ),
                });
            }
            return Ok(PreparedPayload {
                payload: body,
                trailer: TrailerKind::VerifiedCrc32 {
                    body_len,
                    crc32: actual,
                },
            });
        }
        if body_len == raw.len() {
            return Ok(PreparedPayload {
                payload: raw,
                trailer: TrailerKind::AlreadyStripped,
            });
        }
    }
    Ok(PreparedPayload {
        payload: raw,
        trailer: TrailerKind::NoTrailerDeclaration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Big enough to hold the effective epoch offset at `0x402F4`, which is the
    /// whole point of these tests: a real image is 406,620 bytes.
    const TEST_IMAGE_LEN: usize = 0x60000;

    fn image_with(epoch: u32) -> Vec<u8> {
        let mut data = vec![0u8; TEST_IMAGE_LEN];
        data[FAMILY_OFFSET..FAMILY_OFFSET + FAMILY.len()].copy_from_slice(FAMILY.as_bytes());
        data[DEVICE_TYPE_OFFSET..DEVICE_TYPE_OFFSET + 9].copy_from_slice(b"01017-00F");
        data[BUILD_NUMBER_OFFSET..BUILD_NUMBER_OFFSET + 2].copy_from_slice(&67u16.to_le_bytes());
        for offset in EPOCH_CONSTANT_OFFSETS {
            data[offset..offset + 4].copy_from_slice(&epoch.to_le_bytes());
        }
        data
    }

    #[test]
    fn a_header_shorter_than_0x200_is_refused() {
        assert!(FirmwareImage::new(&[0u8; 0x100]).is_err());
    }

    #[test]
    fn header_fields_decode_from_the_documented_offsets() {
        let data = image_with(GPS_EPOCH_UNIX);
        let image = FirmwareImage::new(&data).expect("valid header");
        assert_eq!(image.family(), FAMILY);
        assert!(image.is_m241());
        assert_eq!(image.device_type(), "01017-00F");
        assert_eq!(image.build_number(), Some(67));
    }

    #[test]
    fn both_epoch_occurrences_are_reported_when_the_image_is_stock() {
        let data = image_with(GPS_EPOCH_UNIX);
        let image = FirmwareImage::new(&data).expect("valid header");
        assert_eq!(image.stock_epoch_offsets(), vec![0x402DC, 0x402F4]);
    }

    #[test]
    fn a_patched_image_reports_no_stock_epoch_offsets() {
        // The list is what the patch would change, so a patched image has none.
        // It must not be read as "no constant in this image": the constant is
        // there, carrying the WNRO value.
        let data = image_with(GPS_EPOCH_UNIX_WNRO);
        let image = FirmwareImage::new(&data).expect("valid header");
        assert!(image.stock_epoch_offsets().is_empty());
        assert_eq!(image.effective_epoch(), Some(GPS_EPOCH_UNIX_WNRO));
        assert!(image.is_patched());
    }

    #[test]
    fn only_the_effective_offset_counts_for_epoch_classification() {
        let mut data = image_with(GPS_EPOCH_UNIX);
        // Corrupt the ineffective copy only: the image is still stock.
        data[0x402DC..0x402DC + 4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let image = FirmwareImage::new(&data).expect("valid header");
        assert_eq!(image.effective_epoch(), Some(GPS_EPOCH_UNIX));
        assert!(!image.is_patched());
        assert_eq!(GpsEpoch::from_constant(GPS_EPOCH_UNIX), GpsEpoch::Stock);
    }

    #[test]
    fn a_patched_image_is_recognised() {
        let data = image_with(GPS_EPOCH_UNIX_WNRO);
        let image = FirmwareImage::new(&data).expect("valid header");
        assert!(image.is_patched());
    }

    #[test]
    fn the_shift_is_exactly_1024_weeks() {
        assert_eq!(WNRO_SHIFT_SECONDS, 1024 * 604_800);
        assert_eq!(GPS_EPOCH_UNIX + WNRO_SHIFT_SECONDS, GPS_EPOCH_UNIX_WNRO);
    }

    #[test]
    fn an_unexpected_epoch_is_kept_verbatim() {
        assert_eq!(GpsEpoch::from_constant(1), GpsEpoch::Unexpected(1));
    }

    #[test]
    fn inspect_and_strip_crc32_handles_distribution_dump_stripped_and_corrupt_trailers() {
        // 1. Valid distribution image with 0xF4 = body_len and little-endian CRC-32 trailer.
        let body_len = 4096usize;
        let mut dist = vec![0xAAu8; body_len];
        dist[FW_SIZE_OFFSET..FW_SIZE_OFFSET + 4].copy_from_slice(&(body_len as u32).to_le_bytes());
        let crc = crate::log::kmz::crc32_ieee(&dist);
        dist.extend_from_slice(&crc.to_le_bytes());

        let prepared = inspect_and_strip_crc32(&dist).expect("valid CRC-32 trailer");
        assert_eq!(prepared.payload.len(), body_len);
        assert_eq!(prepared.payload, &dist[..body_len]);
        assert_eq!(
            prepared.trailer,
            TrailerKind::VerifiedCrc32 {
                body_len,
                crc32: crc
            }
        );

        // 2. Single-bit flip in trailer or body must be refused immediately.
        let mut bad_crc = dist.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0x01;
        let err = inspect_and_strip_crc32(&bad_crc).expect_err("corrupt CRC-32 must fail");
        assert!(matches!(err, Error::Safety { .. }));

        // 3. Hardware dump with 0xF4 = body_len and trailing FF FF FF FF stays intact.
        let mut dump = vec![0x55u8; body_len];
        dump[FW_SIZE_OFFSET..FW_SIZE_OFFSET + 4].copy_from_slice(&(body_len as u32).to_le_bytes());
        dump.extend_from_slice(&ERASED_TRAILER);
        let prepared_dump = inspect_and_strip_crc32(&dump).expect("erased dump trailer");
        assert_eq!(prepared_dump.payload.len(), dump.len());
        assert_eq!(prepared_dump.trailer, TrailerKind::ErasedDump { body_len });

        // 4. Already-stripped image (0xF4 == raw.len()) stays intact.
        let mut stripped = vec![0x33u8; body_len];
        stripped[FW_SIZE_OFFSET..FW_SIZE_OFFSET + 4]
            .copy_from_slice(&(body_len as u32).to_le_bytes());
        let prepared_stripped = inspect_and_strip_crc32(&stripped).expect("already stripped");
        assert_eq!(prepared_stripped.payload.len(), body_len);
        assert_eq!(prepared_stripped.trailer, TrailerKind::AlreadyStripped);

        // 5. Custom / synthetic image without matching 0xF4 stays intact.
        let mut custom = vec![0xFFu8; body_len];
        custom[0..4].copy_from_slice(&[0x18, 0xF0, 0x9F, 0xE5]);
        let prepared_custom = inspect_and_strip_crc32(&custom).expect("no trailer declaration");
        assert_eq!(prepared_custom.payload.len(), body_len);
        assert_eq!(prepared_custom.trailer, TrailerKind::NoTrailerDeclaration);
    }
}
