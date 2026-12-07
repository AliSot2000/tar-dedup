//! Seekable sqlite trailer appended after a finished compressed archive stream.
//!
//! Layout (file absolute):
//! `MAGIC | sha1(archive[0..offset)) | xz_bytes(-9e) | sha1(xz_bytes) | MAGIC | offset_u64_le`
//! where `offset` points at the first `MAGIC`. The first digest covers the
//! finished compressed archive (bytes before the footer); it is verified once at
//! extract install and downgraded to a warning under `--force`. The second digest
//! covers the compressed catalog blob. Layout is NOT backwards compatible before
//! v1.0.0 (no production archives exist yet).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::progress::ProgressBar;
use sha1::{Digest, Sha1};

use crate::common::hash::hash_file_range;
use crate::common::timed;
use crate::compression::{compress_footer_bytes, decompress_footer_bytes};
use crate::error::{Error, Result};
use crate::shutdown::Shutdown;

pub const FOOTER_MAGIC: &[u8] = b"Tar-Dedup-SQLite-Footer";
const SHA1_LEN: u64 = 20;
const OFFSET_LEN: u64 = 8;

fn footer_fixed_overhead() -> u64 {
    FOOTER_MAGIC.len() as u64 + SHA1_LEN + SHA1_LEN + FOOTER_MAGIC.len() as u64 + OFFSET_LEN
}

/// Stream-hash the first `len` bytes of `archive_path`, sizing/positioning `bar`.
fn hash_archive_bytes(archive_path: &Path, len: u64, shutdown: &Shutdown,
    bar: Option<&ProgressBar>)
    -> Result<[u8; 20]> {
    if let Some(bar) = bar {
        bar.set_length(len);
        bar.set_position(0);
    }
    hash_file_range(archive_path, 0, len, shutdown, bar)
}

/// Locate the footer in `file`: `Some(offset)` when a footer is present (trailing
/// MAGIC + valid offset + leading MAGIC at the offset), `None` when absent. The
/// leading-MAGIC mismatch after the presence gate is corruption, not absence.
fn locate_footer(archive_path: &Path, file: &mut File, len: u64) -> Result<Option<u64>> {
    let magic_len = FOOTER_MAGIC.len() as u64;
    let min_len = footer_fixed_overhead();
    if len < min_len {
        return Ok(None);
    }
    // Presence gate: trailing MAGIC (right before the u64 offset) + offset validity.
    file.seek(SeekFrom::Start(len - OFFSET_LEN - magic_len))
        .map_err(|e| Error::io(archive_path, e))?;
    let mut magic = vec![0u8; FOOTER_MAGIC.len()];
    file.read_exact(&mut magic)
        .map_err(|e| Error::io(archive_path, e))?;
    if magic != FOOTER_MAGIC {
        return Ok(None);
    }

    // Parse the offset from the last 8 bytes.
    file.seek(SeekFrom::Start(len - OFFSET_LEN))
        .map_err(|e| Error::io(archive_path, e))?;
    let mut off_buf = [0u8; 8];
    file.read_exact(&mut off_buf)
        .map_err(|e| Error::io(archive_path, e))?;
    let offset = u64::from_le_bytes(off_buf);
    if offset.checked_add(min_len).is_none_or(|end| end > len) {
        return Ok(None);
    }

    // Parse the first MAGIC Bytes.
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| Error::io(archive_path, e))?;
    file.read_exact(&mut magic)
        .map_err(|e| Error::io(archive_path, e))?;
    if magic != FOOTER_MAGIC {
        return Err(Error::Config(format!(
            "footer magic mismatch at offset {offset} in {}",
            archive_path.display()
        )));
    }
    Ok(Some(offset))
}

/// Append footer after the compression stream has closed and the work DB is finalized.
/// `bar`, when given, reports the progress of hashing the finished compressed archive.
pub fn write_footer(
    archive_path: &Path,
    sqlite_path: &Path,
    shutdown: &Shutdown,
    bar: Option<&ProgressBar>)
    -> Result<()> {
    
    let db_len = std::fs::metadata(sqlite_path)
        .map_err(|e| Error::io(sqlite_path, e))?
        .len();
    tracing::info!(
        "starting footer database snapshot: reading {} ({db_len} bytes)",
        sqlite_path.display(),
    );
    let mut db_bytes = Vec::new();
    File::open(sqlite_path)
        .and_then(|mut f| f.read_to_end(&mut db_bytes))
        .map_err(|e| Error::io(sqlite_path, e))?;
    tracing::info!("footer database snapshot read: {} bytes", db_bytes.len());

    tracing::info!("starting footer database compression (xz -9e)");
    let xz_db_bytes = compress_footer_bytes(&db_bytes)?;
    tracing::info!(
        "footer database compressed: {} -> {} bytes",
        db_bytes.len(),
        xz_db_bytes.len(),
    );
    let offset = std::fs::metadata(archive_path)
        .map_err(|e| Error::io(archive_path, e))?
        .len();
    // Integrity of the finished compressed archive: hash [0..offset). Timed for
    // the log only; the phase ledger Stop already happened before this point.
    if let Some(bar) = bar {
        bar.set_message("hashing archive content");
    }
    tracing::info!("starting archive hash computation: {offset} bytes");
    let content_digest = timed(
        || hash_archive_bytes(archive_path, offset, shutdown, bar),
        "archive integrity",
    )?;
    tracing::info!("archive hash computation done: {offset} bytes");

    tracing::info!("starting footer database hash");
    let xz_db_digest = Sha1::digest(&xz_db_bytes);
    tracing::info!("footer database hash done: {} bytes", xz_db_bytes.len());

    tracing::info!("writing footer trailer and syncing");
    let mut out = OpenOptions::new()
        .append(true)
        .open(archive_path)
        .map_err(|e| Error::io(archive_path, e))?;

    out.write_all(FOOTER_MAGIC)
        .and_then(|_| out.write_all(&content_digest))
        .and_then(|_| out.write_all(&xz_db_bytes))
        .and_then(|_| out.write_all(&xz_db_digest))
        .and_then(|_| out.write_all(FOOTER_MAGIC))
        .and_then(|_| out.write_all(&offset.to_le_bytes()))
        .and_then(|_| out.sync_all())
        .map_err(|e| Error::io(archive_path, e))?;
    tracing::info!(
        "footer trailer written; archive is now {} bytes",
        offset + footer_fixed_overhead() + xz_db_bytes.len() as u64,
    );
    Ok(())
}

/// True when `archive_path` exists and carries a valid seekable sqlite footer.
pub fn has_valid_footer(archive_path: &Path) -> bool {
    if !archive_path.is_file() {
        return false;
    }
    tracing::info!("checking archive footer: {}", archive_path.display());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "tar-dedup-footer-check-{}-{nanos}.sqlite",
        std::process::id()
    ));
    let ok = matches!(read_footer(archive_path, &tmp), Ok(true));
    let _ = std::fs::remove_file(&tmp);
    if ok {
        tracing::info!("archive footer valid: {}", archive_path.display());
    } else {
        tracing::debug!("archive footer absent or invalid: {}", archive_path.display());
    }
    ok
}

/// Extract the footer sqlite to `dest` if a valid footer is present.
///
/// Returns `Ok(true)` when a valid footer was present and extracted to `dest`,
/// `Ok(false)` when no footer is present, and `Err(_)` when a footer structure is
/// present but failed to extract (corrupt magic/sha1/xz, decompress, or I/O).
pub fn read_footer(archive_path: &Path, dest: &Path) -> Result<bool> {
    let mut file = File::open(archive_path).map_err(|e| Error::io(archive_path, e))?;
    let len = file
        .metadata()
        .map_err(|e| Error::io(archive_path, e))?
        .len();
    let Some(layout) = FooterLayout::from_file(archive_path, &mut file, len)? else {
        return Ok(false);
    };

    tracing::info!(
        "starting footer catalog extraction: {} compressed bytes",
        layout.xz_len,
    );
    // Read the stored xz catalog blob.
    file.seek(SeekFrom::Start(layout.xz_start))
        .map_err(|e| Error::io(archive_path, e))?;
    let mut xz_bytes = vec![0u8; layout.xz_len as usize];
    file.read_exact(&mut xz_bytes)
        .map_err(|e| Error::io(archive_path, e))?;

    // Check SHA of the xz stream.
    let expected = Sha1::digest(&xz_bytes);
    if layout.xz_digest != expected.as_slice() {
        return Err(Error::Config(format!(
            "footer xz sha1 mismatch in {}",
            archive_path.display()
        )));
    }

    // Decompress opaque catalog blob; sqlite validity is checked when the DB is opened.
    let db_bytes = decompress_footer_bytes(&xz_bytes)?;
    tracing::info!(
        "footer catalog decompressed: {} -> {} bytes",
        layout.xz_len,
        db_bytes.len(),
    );

    // Create parent and write extracted db to disk.
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    std::fs::write(dest, &db_bytes).map_err(|e| Error::io(dest, e))?;
    tracing::info!("footer catalog extracted to {}", dest.display());
    Ok(true)
}

/// Verify the sha1 of the finished compressed archive content stored in the footer.
///
/// Returns `Ok(true)` when the stored digest matches `archive[0..offset)`,
/// `Ok(false)` when it does not (content corruption or no footer), and `Err` when
/// the footer structure cannot be read. `bar`, when given, reports the hash
/// progress over the archive content.
pub fn verify_archive_integrity(archive_path: &Path, shutdown: &Shutdown,
    bar: Option<&ProgressBar>)
    -> Result<bool> {
    let mut file = File::open(archive_path).map_err(|e| Error::io(archive_path, e))?;
    let len = file
        .metadata()
        .map_err(|e| Error::io(archive_path, e))?
        .len();
    let Some(layout) = FooterLayout::from_file(archive_path, &mut file, len)? else {
        return Ok(false);
    };
    tracing::info!(
        "starting archive content hash: {} bytes",
        layout.offset,
    );
    let started = std::time::Instant::now();
    let actual = hash_archive_bytes(archive_path, layout.offset, shutdown, bar)?;
    let ok = actual == layout.content_digest;
    if ok {
        tracing::info!(
            "archive content hash done: match ({} bytes in {})",
            layout.offset,
            crate::common::formatting::format_elapsed(started.elapsed()),
        );
    } else {
        tracing::warn!(
            "archive content hash done: MISMATCH ({} bytes in {})",
            layout.offset,
            crate::common::formatting::format_elapsed(started.elapsed()),
        );
    }
    Ok(ok)
}

/// Convenience: extract footer DB next to the archive under a given name.
/// Returns `None` when the archive carries no footer.
pub fn extract_footer_db(archive_path: &Path, dest_dir: &Path) -> Result<Option<PathBuf>> {
    let dest = dest_dir.join("footer-snapshot.sqlite");
    if read_footer(archive_path, &dest)? {
        Ok(Some(dest))
    } else {
        Ok(None)
    }
}

/// Verdict of a full footer integrity check ([`verify_footer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityVerdict {
    /// Both stored digests match the archive.
    Ok,
    /// No seekable footer trailer is present.
    NoFooter,
    /// A trailer is present but malformed (leading magic/offset mismatch or size underflow).
    InvalidFooter,
    /// `sha1(archive[0..offset))` differs from the stored content digest.
    ContentMismatch,
    /// `sha1(xz catalog blob)` differs from the stored xz digest.
    DatabaseMismatch,
    /// Both digests mismatch.
    BothMismatch,
}

/// Parsed seekable footer trailer: the two stored digests and the xz blob range.
///
/// Layout: `MAGIC | content_digest | xz_bytes | xz_digest | MAGIC | offset_le(8)`.
struct FooterLayout {
    /// Start of the trailer (points at the leading MAGIC).
    offset: u64,
    /// Stored `sha1(archive[0..offset))`.
    content_digest: [u8; 20],
    /// Start of the stored xz catalog blob (`offset + MAGIC + SHA1_LEN`).
    xz_start: u64,
    /// Length of the stored xz catalog blob.
    xz_len: u64,
    /// Stored `sha1(xz blob)` (read at `xz_start + xz_len`).
    xz_digest: [u8; 20],
}

impl FooterLayout {
    /// Parse the trailer of `file` (which must be at least `len` bytes long).
    ///
    /// `Ok(None)` = no footer present, `Err(Config(..))` = trailer present but
    /// corrupt, `Err(io)` = filesystem failure.
    fn from_file(archive_path: &Path, file: &mut File, len: u64) -> Result<Option<Self>> {
        let Some(offset) = locate_footer(archive_path, file, len)? else {
            return Ok(None);
        };
        let magic_len = FOOTER_MAGIC.len() as u64;
        // locate_footer leaves the cursor right after the leading MAGIC.
        let mut content_digest = [0u8; 20];
        file.read_exact(&mut content_digest)
            .map_err(|e| Error::io(archive_path, e))?;

        let xz_start = offset + magic_len + SHA1_LEN;
        // locate_footer's presence gate already guarantees `offset + fixed <= len`,
        // so the xz length can never underflow here.
        debug_assert!(
            offset.saturating_add(footer_fixed_overhead()) <= len,
            "PRECONDITION: locate_footer ensures offset + fixed <= len",
        );
        let xz_len = len - (offset + footer_fixed_overhead());

        let mut xz_digest = [0u8; 20];
        file.seek(SeekFrom::Start(xz_start + xz_len))
            .map_err(|e| Error::io(archive_path, e))?;
        file.read_exact(&mut xz_digest)
            .map_err(|e| Error::io(archive_path, e))?;

        Ok(Some(Self { offset, content_digest, xz_start, xz_len, xz_digest }))
    }
}

/// Verify the footer's two integrity digests: the finished compressed archive
/// content (`[0..offset)`) and the stored xz catalog blob (hashed **as stored**,
/// without decompression). `bar`, when given, is sized to `offset + xz_len` and
/// reports both passes. `Err` is a generic filesystem failure (open/seek/read);
/// the [`IntegrityVerdict`] distinguishes structure problems from hash mismatches.
pub fn verify_footer(archive_path: &Path, shutdown: &Shutdown, bar: Option<&ProgressBar>)
    -> Result<IntegrityVerdict> {
    tracing::info!("starting footer verification: {}", archive_path.display());
    let mut file = File::open(archive_path).map_err(|e| Error::io(archive_path, e))?;
    let len = file
        .metadata()
        .map_err(|e| Error::io(archive_path, e))?
        .len();

    let layout = match FooterLayout::from_file(archive_path, &mut file, len) {
        Ok(Some(l)) => l,
        // Leading-magic mismatch / malformed trailer: present but corrupt.
        Ok(None) => return Ok(IntegrityVerdict::NoFooter),
        Err(Error::Config(_)) => return Ok(IntegrityVerdict::InvalidFooter),
        Err(e) => return Err(e),
    };

    if let Some(bar) = bar {
        bar.set_length(layout.offset + layout.xz_len);
        bar.set_position(0);
        bar.set_message("hashing archive content");
    }
    tracing::info!("starting archive content hash: {} bytes", layout.offset);
    let content_match =
        hash_file_range(archive_path, 0, layout.offset, shutdown, bar)? == layout.content_digest;
    tracing::info!("archive content hash done: {}", if content_match { "match" } else { "MISMATCH" });

    if let Some(bar) = bar {
        bar.set_message("hashing database");
    }
    tracing::info!("starting footer database hash: {} bytes", layout.xz_len);
    let db_match =
        hash_file_range(archive_path, layout.xz_start, layout.xz_len, shutdown, bar)?
            == layout.xz_digest;
    tracing::info!("footer database hash done: {}", if db_match { "match" } else { "MISMATCH" });

    let verdict = match (content_match, db_match) {
        (true, true) => IntegrityVerdict::Ok,
        (false, true) => IntegrityVerdict::ContentMismatch,
        (true, false) => IntegrityVerdict::DatabaseMismatch,
        (false, false) => IntegrityVerdict::BothMismatch,
    };
    tracing::info!("footer verification done: {verdict:?}");
    Ok(verdict)
}

//==================================================================================================
// Testing
//==================================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::test_support::{build_archive, build_footer_archive, corrupt_byte};

    /// The footer's `u64 offset` (LE) lives in the last 8 bytes of the file and
    /// points at the leading `FOOTER_MAGIC` (the start of the trailer).
    fn footer_offset(path: &Path) -> u64 {
        let mut f = File::open(path).expect("open");
        let len = f.metadata().expect("meta").len();
        f.seek(SeekFrom::Start(len - 8)).expect("seek");
        let mut buf = [0u8; 8];
        f.read_exact(&mut buf).expect("read");
        u64::from_le_bytes(buf)
    }

    #[test]
    fn verify_integrity_true_on_valid_footer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        assert!(verify_archive_integrity(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"));
    }

    #[test]
    fn verify_integrity_false_on_content_corruption() {
        // A byte flipped in the hashed content region [0, offset) changes the
        // digest without breaking the footer structure → Ok(false).
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        corrupt_byte(&config.paths.archive_path, 1024);
        assert!(!verify_archive_integrity(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"));
    }

    #[test]
    fn verify_integrity_err_on_leading_magic_corruption() {
        // The presence gate (trailing MAGIC + offset) passes but the leading
        // MAGIC at `offset` no longer matches → locate_footer Err(Config).
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        corrupt_byte(&config.paths.archive_path, footer_offset(&config.paths.archive_path));
        assert!(matches!(
            verify_archive_integrity(&config.paths.archive_path, &Shutdown::detached(), None),
            Err(Error::Config(_)),
        ));
    }

    #[test]
    fn verify_integrity_false_without_footer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_archive(dir.path());
        assert!(!verify_archive_integrity(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"));
    }

    #[test]
    fn read_footer_roundtrip_extracts_openable_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        let dest = dir.path().join("extracted.sqlite");
        assert!(read_footer(&config.paths.archive_path, &dest).expect("read footer"));
        assert!(dest.is_file());
        // The payload decompresses to a real sqlite catalog.
        let db = Database::open(&dest).expect("open extracted footer db");
        assert!(db.count_entries().expect("entries") >= 2);
    }

    #[test]
    fn read_footer_none_without_footer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_archive(dir.path());
        let dest = dir.path().join("nope.sqlite");
        assert!(!read_footer(&config.paths.archive_path, &dest).expect("no footer"));
        assert!(!dest.exists());
    }

    #[test]
    fn verify_footer_ok_on_valid_footer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        assert_eq!(
            verify_footer(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"),
            IntegrityVerdict::Ok,
        );
    }

    #[test]
    fn verify_footer_no_footer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_archive(dir.path());
        assert_eq!(
            verify_footer(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"),
            IntegrityVerdict::NoFooter,
        );
    }

    #[test]
    fn verify_footer_invalid_format_on_leading_magic_corruption() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        corrupt_byte(&config.paths.archive_path, footer_offset(&config.paths.archive_path));
        assert_eq!(
            verify_footer(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"),
            IntegrityVerdict::InvalidFooter,
        );
    }

    #[test]
    fn verify_footer_content_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        corrupt_byte(&config.paths.archive_path, 1024);
        assert_eq!(
            verify_footer(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"),
            IntegrityVerdict::ContentMismatch,
        );
    }

    #[test]
    fn verify_footer_database_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        // A byte inside the stored xz catalog blob (after leading MAGIC + content digest).
        corrupt_byte(
            &config.paths.archive_path,
            footer_offset(&config.paths.archive_path) + FOOTER_MAGIC.len() as u64 + SHA1_LEN,
        );
        assert_eq!(
            verify_footer(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"),
            IntegrityVerdict::DatabaseMismatch,
        );
    }

    #[test]
    fn verify_footer_both_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_footer_archive(dir.path());
        corrupt_byte(&config.paths.archive_path, 1024);
        corrupt_byte(
            &config.paths.archive_path,
            footer_offset(&config.paths.archive_path) + FOOTER_MAGIC.len() as u64 + SHA1_LEN + 5,
        );
        assert_eq!(
            verify_footer(&config.paths.archive_path, &Shutdown::detached(), None).expect("verify"),
            IntegrityVerdict::BothMismatch,
        );
    }

    #[test]
    fn write_footer_force_interrupt_leaves_archive_footerless() {
        // A force abort during the content-hash pass must propagate Interrupted
        // and append nothing: the archive stays a complete-but-footerless stream
        // that a resume can finish with a footer-only step.
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, _m) = build_archive(dir.path());
        let baseline = std::fs::metadata(&config.paths.archive_path).expect("meta").len();
        // `build_archive` already minted the working catalog next to the archive.
        let catalog = dir.path().join("catalog.sqlite");
        assert!(catalog.is_file(), "catalog precondition");

        let sh = Shutdown::detached();
        sh.request_force();
        match write_footer(&config.paths.archive_path, &catalog, &sh, None) {
            Err(Error::Interrupted) => {}
            other => panic!("expected Interrupted, got {other:?}"),
        }
        assert!(!has_valid_footer(&config.paths.archive_path));
        assert_eq!(
            std::fs::metadata(&config.paths.archive_path).expect("meta").len(),
            baseline,
            "footer must not be appended after an interrupted hash"
        );

        // A clean retry (as a resume would) appends the footer successfully.
        write_footer(&config.paths.archive_path, &catalog, &Shutdown::detached(), None)
            .expect("retry write");
        assert!(has_valid_footer(&config.paths.archive_path));
    }

    #[cfg(feature = "test-compression")]
    #[test]
    fn compressed_stream_with_footer_reads_back() {
        use crate::config::{CompressionFormat, CompressionSettings};
        use crate::shutdown::Shutdown;
        use crate::tar_reader::open_tar_archive;
        use crate::tar_writer::TarWriter;
        use crate::test_support::{TEST_PAYLOAD_SIZE_BYTES, pseudo_random};

        let dir = tempfile::tempdir().expect("tempdir");

        // A real xz -9e archive stream (compressed tar), not the uncompressed fixture.
        let payload = pseudo_random(TEST_PAYLOAD_SIZE_BYTES);
        let in_file = dir.path().join("payload.bin");
        std::fs::write(&in_file, &payload).expect("write payload");
        let archive_path = dir.path().join("archive.tar.xz");
        let mut settings = CompressionSettings::default();
        settings.format = CompressionFormat::Xz;
        settings.level = 9;
        settings.xz_advanced.extreme = Some(true);
        let mut writer = TarWriter::open(
            archive_path.clone(),
            &settings,
            1,
            Shutdown::detached(),
            false,
        ).expect("open xz writer");
        writer.append_path(&in_file, "payload.bin", |_| {}).expect("append");
        writer.finalize(true).expect("finalize xz stream");

        let catalog = dir.path().join("catalog.sqlite");
        crate::test_support::write_catalog(&catalog);
        write_footer(&archive_path, &catalog, &Shutdown::detached(), None).expect("write footer");

        assert!(
            verify_archive_integrity(&archive_path, &Shutdown::detached(), None).expect("verify"),
            "compressed archive content must hash clean against the footer"
        );
        let dest = dir.path().join("extracted.sqlite");
        assert!(read_footer(&archive_path, &dest).expect("read footer"));
        assert!(dest.is_file());

        let mut ar = open_tar_archive(&archive_path, &CompressionFormat::Xz).expect("open tar");
        let mut entries = ar.entries().expect("entries");
        let mut entry = entries.next().expect("one member").expect("entry");
        assert_eq!(entry.path().expect("path").to_string_lossy(), "payload.bin");
        let mut got = Vec::new();
        entry.read_to_end(&mut got).expect("read member");
        assert_eq!(got, payload);
    }
}
