//! Shared work-directory cleanup for archive (`.astage`) and extract (`.estage`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};

use crate::common::files::copy_file_reflink;
use crate::config::{DbRetention, WorkLayout, archive_stem};
use crate::error::{Error, Result};

pub use crate::config::CleanupMode;

/// Never touches archive or extraction trees (except relocating a kept DB).
pub fn cleanup_workdir(config: &impl WorkLayout, mode: CleanupMode, bypass: bool) -> Result<()> {
    let work = config.paths().work_dir.clone();
    tracing::info!("starting cleanup: {}", work.display());
    remove_temp_files(config);
    let db_path = config.paths().db_path();
    let keep_db = resolve_keep_db(config, mode, &db_path)?;

    if keep_db && db_path.is_file() {
        if bypass {
            // Stage is kept in place: leave the DB where it is (it lives inside
            // the work dir already). No rename, no timestamped copy.
            tracing::info!("kept database in place: {}", db_path.display());
        } else {
            let dest = retained_db_path(config, mode);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
            }
            let dest = move_db_file(&db_path, dest)?;
            tracing::info!("kept database: {}", dest.display());
        }
    } else if db_path.is_file() {
        fs::remove_file(&db_path).map_err(|e| Error::io(&db_path, e))?;
    }

    if !config.cleanup().keep_stage.always() {
        let work = &config.paths().work_dir;
        if work.is_dir() {
            match fs::remove_dir_all(work) {
                Ok(_) => (),
                Err(e) => tracing::warn!(
                    "failed to remove work dir {}: {}; leaving in place",
                    work.display(),
                    e,
                ),
            }
        }
    }

    tracing::info!("cleanup done: {}", work.display());
    Ok(())
}

/// Wipe work dir for `--fresh` (ignores keep flags).
pub fn reset_workdir(config: &impl WorkLayout) -> Result<()> {
    let work = config.paths().work_dir.clone();
    tracing::info!("starting fresh work-dir reset: {}", work.display());
    let db_path = config.paths().db_path();
    if db_path.is_file() {
        fs::remove_file(&db_path).map_err(|e| Error::io(&db_path, e))?;
    }
    remove_temp_files(config);
    if work.is_dir() {
        fs::remove_dir_all(&work).map_err(|e| Error::io(&work, e))?;
    }
    tracing::info!("fresh work-dir reset done: {}", work.display());
    Ok(())
}

fn remove_temp_files(config: &impl WorkLayout) {
    for name in [".snapshot-ingest.tmp", ".snapshot-for-tar.sqlite", ".lock"] {
        let p = config.paths().work_dir.join(name);
        if p.is_file() {
            let _ = fs::remove_file(&p);
        }
    }
}

fn resolve_keep_db(config: &impl WorkLayout, mode: CleanupMode, db_path: &Path)
    -> Result<bool> {
    match config.cleanup().db_retention {
        DbRetention::Always => Ok(true),
        DbRetention::Never => Ok(false),
        // On-error retention counts the recorded errors before the DB is moved
        // or deleted. `--no-errors` records nothing, so the count is 0 and the
        // DB is dropped (mirrors the validation-time warn).
        DbRetention::OnError => {
            if !db_path.is_file() {
                return Ok(false);
            }
            let db = crate::db::Database::open(db_path)?;
            Ok(db.count_pipeline_errors(mode)? > 0)
        }
    }
}

fn retained_db_path(config: &impl WorkLayout, mode: CleanupMode) -> PathBuf {
    let stem = archive_stem(&config.paths().archive_path);
    config.kept_db_parent(mode).join(retained_db_name(&stem, Utc::now()))
}

/// `{ts}_{stem}.sqlite` with a second-precision UTC timestamp (`Z`), independent
/// of logging/`--log-time`. Used purely as a collision witness.
fn retained_db_name(stem: &str, ts: DateTime<Utc>) -> String {
    let ts = ts.to_rfc3339_opts(SecondsFormat::Secs, true);
    format!("{ts}_{stem}.sqlite")
}

fn sanitized_db_name(name: &str) -> String {
    name.replace(':', "-")
}

/// Move the retained DB into place. Falls back to a colon-free name when the
/// filesystem rejects `:`, and to copy+unlink when the destination is on a
/// different filesystem (e.g. a local `--work-dir` with the archive on a NAS).
fn move_db_file(src: &Path, dest: PathBuf) -> Result<PathBuf> {
    match fs::rename(src, &dest) {
        Ok(()) => Ok(dest),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            let alt = sanitized_path(&dest);
            if alt == dest {
                return Err(Error::io(&dest, e));
            }
            fs::rename(src, &alt).map_err(|e| Error::io(&alt, e))?;
            Ok(alt)
        }
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            match copy_then_remove(src, &dest) {
                Ok(()) => Ok(dest),
                Err(first) => {
                    let alt = sanitized_path(&dest);
                    if alt == dest {
                        return Err(first);
                    }
                    copy_then_remove(src, &alt)?;
                    Ok(alt)
                }
            }
        }
        Err(e) => Err(Error::io(&dest, e)),
    }
}

fn sanitized_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .expect("PRECONDITION: retained db path has a file name")
        .to_string_lossy();
    path.with_file_name(sanitized_db_name(&name))
}

fn copy_then_remove(src: &Path, dest: &Path) -> Result<()> {
    copy_file_reflink(src, dest)?;
    fs::remove_file(src).map_err(|e| Error::io(src, e))
}

// ---------------------------------------------------------------------------------------------------------------------
// TEST
// ---------------------------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StageKeep;
    use crate::test_support::{ExtractWorld, TestWorld};

    const TEMP_NAMES: [&str; 3] = [".snapshot-ingest.tmp", ".snapshot-for-tar.sqlite", ".lock"];

    /// True when the effective uid is root (the warn-and-keep remove-failure
    /// paths cannot be forced as root, since write permissions are bypassed).
    fn running_as_root() -> bool {
        nix::unistd::geteuid().is_root()
    }

    fn seed_work_dir_files(world_config: &impl WorkLayout) {
        for name in TEMP_NAMES {
            std::fs::write(world_config.paths().work_dir.join(name), b"x").expect("write temp");
        }
        // The DB itself: opening a Database at db_path() creates the file.
        assert!(world_config.paths().db_path().is_file(), "db present");
    }

    /// Every relation that `cleanup_workdir` may see is exercised via the shared
    /// archive world; extract differs only in `kept_db_parent`.
    fn archive_world(keep_db: bool, keep_stage: bool, materialize_db: bool) -> TestWorld {
        let world = TestWorld::tuned(|c| {
            c.process.cleanup.db_retention = if keep_db {
                DbRetention::Always
            } else {
                DbRetention::Never
            };
            c.process.cleanup.keep_stage = if keep_stage {
                StageKeep::Always
            } else {
                StageKeep::Never
            };
        });
        if materialize_db {
            seed_work_dir_files(&world.config);
        }
        world
    }

    fn kept_dbs_in(parent: &std::path::Path, stem: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(parent).expect("read parent") {
            let p = entry.expect("entry").path();
            if p.extension().map(|e| e == "sqlite").unwrap_or(false) && p.file_name().unwrap_or_default().to_string_lossy().ends_with(&format!("_{stem}.sqlite")) {
                out.push(p);
            }
        }
        out
    }

    fn assert_kept_only(db_before: Option<PathBuf>, root: &std::path::Path, stem: &str) {
        // The original db_path no longer holds the db; exactly one kept copy exists.
        if let Some(db_before) = db_before {
            assert!(!db_before.is_file(), "original db must be gone");
        }
        let kept = kept_dbs_in(root, stem);
        assert_eq!(kept.len(), 1, "kept dbs under {root:?}: {kept:?}");
        assert!(kept[0].is_file(), "kept db exists at {}", kept[0].display());
    }

    #[test]
    fn cleanup_workdir_keep_db_renames_beside_archive() {
        let world = archive_world(true, false, true);
        let db_before = world.config.paths.db_path();
        let parent = crate::config::path_parent(&world.config.paths.archive_path);
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup");
        assert_kept_only(Some(db_before), &parent, "test");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed");
    }

    #[test]
    fn cleanup_workdir_keep_db_renames_under_extraction_root() {
        // Extract mode: kept_db_parent is the extraction root, not the archive parent.
        let world = ExtractWorld::with_config(|dp| {
            let mut c = crate::config::ExtractConfig::for_scan_test(
                dp.join("archive.tar"),
                dp.join("estage"),
                dp.join("out"),
            );
            c.process.cleanup.db_retention = DbRetention::Always;
            c
        });
        seed_work_dir_files(&world.config);
        let db_before = world.config.paths.db_path();
        let root = world.config.paths.extraction_root().to_path_buf();
        cleanup_workdir(&world.config, CleanupMode::Extract, false).expect("cleanup");
        assert_kept_only(Some(db_before), &root, "archive");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed");
    }

    #[test]
    fn cleanup_workdir_bypass_keeps_db_in_place() {
        // Bypass product: the kept DB stays at db_path (the baked catalog) rather
        // than being renamed to the timestamped kept location. Work dir survives
        // too because bypass forces keep_stage=Always.
        let world = archive_world(true, true, true);
        let db_before = world.config.paths.db_path();
        let parent = crate::config::path_parent(&world.config.paths.archive_path);
        cleanup_workdir(&world.config, CleanupMode::Archive, true).expect("cleanup");
        assert!(db_before.is_file(), "db kept at db_path (catalog in place)");
        assert!(kept_dbs_in(&parent, "test").is_empty(), "no renamed copy for bypass");
        assert!(world.config.paths.work_dir.is_dir(), "work dir (product) kept");
    }

    #[test]
    fn cleanup_workdir_without_keep_db_removes_database_and_work_dir() {
        let world = archive_world(false, false, true);
        let db_before = world.config.paths.db_path();
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup");
        assert!(!db_before.is_file(), "db removed");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed");
    }

    #[test]
    fn cleanup_workdir_keep_stage_keeps_work_dir_and_temp_files() {
        let world = archive_world(false, true, true);
        let db_before = world.config.paths.db_path();
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup");
        assert!(!db_before.is_file(), "db removed");
        assert!(world.config.paths.work_dir.is_dir(), "work dir kept");
        for name in TEMP_NAMES {
            assert!(
                !world.config.paths.work_dir.join(name).exists(),
                "temp file {name} removed"
            );
        }
    }

    #[test]
    fn cleanup_workdir_no_db_materialized_skips_rename_and_removes_work_dir() {
        // No db file -> the keep_db rename arm is skipped, work dir still removed.
        let world = archive_world(true, false, false);
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed");
    }

    #[test]
    fn cleanup_workdir_absent_work_dir_is_ok() {
        let world = archive_world(false, false, false);
        std::fs::remove_dir_all(&world.config.paths.work_dir).expect("remove work dir");
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup absent work");
    }

    #[test]
    fn cleanup_workdir_remove_failure_warns_and_keeps_work_dir() {
        if running_as_root() {
            return;
        }
        let world = archive_world(false, false, true);
        // Read-only subtree with a member file makes remove_dir_all fail with
        // EACCES (unlink needs write on the dir holding the file); the helper
        // must warn and keep the work dir in place.
        let readonly = world.config.paths.work_dir.join("sub").join("ro");
        std::fs::create_dir_all(&readonly).expect("create readonly subtree");
        std::fs::write(readonly.join("member.txt"), b"x").expect("write member");
        std::fs::set_permissions(&readonly, std::os::unix::fs::PermissionsExt::from_mode(0o555))
            .expect("chmod ro");
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup warns");
        assert!(world.config.paths.work_dir.is_dir(), "work dir left behind");
        // Restore permissions so the tempdir drop can clean up.
        std::fs::set_permissions(&readonly, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod back");
    }

    #[test]
    fn reset_workdir_removes_everything_ignoring_keep_flags() {
        let world = archive_world(true, true, true);
        let db_before = world.config.paths.db_path();
        reset_workdir(&world.config).expect("reset");
        assert!(!db_before.is_file(), "db removed");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed despite keep_stage");
    }

    #[test]
    fn reset_workdir_absent_work_dir_is_ok() {
        let world = archive_world(false, false, false);
        std::fs::remove_dir_all(&world.config.paths.work_dir).expect("remove work dir");
        reset_workdir(&world.config).expect("reset absent work");
    }

    #[test]
    fn reset_workdir_remove_failure_propagates() {
        if running_as_root() {
            return;
        }
        let world = archive_world(false, false, true);
        let readonly = world.config.paths.work_dir.join("sub").join("ro");
        std::fs::create_dir_all(&readonly).expect("create");
        std::fs::write(readonly.join("member.txt"), b"x").expect("write member");
        std::fs::set_permissions(&readonly, std::os::unix::fs::PermissionsExt::from_mode(0o555))
            .expect("chmod ro");
        // reset is strict: the failing remove surfaces as an Err (not a warn).
        assert!(reset_workdir(&world.config).is_err(), "reset must fail");
        std::fs::set_permissions(&readonly, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod back");
    }

    #[test]
    fn reset_workdir_removes_temp_files() {
        let world = archive_world(false, true, true); // keep_stage stops the work-dir wipe
        for name in TEMP_NAMES {
            assert!(world.config.paths.work_dir.join(name).is_file(), "{name} seeded");
        }
        reset_workdir(&world.config).expect("reset");
        assert!(
            !world.config.paths.work_dir.exists(),
            "reset wipes work dir regardless of keep flags"
        );
    }

    /// `on-error` retention: a DB with recorded errors is renamed to the kept
    /// location; a clean DB is dropped.
    #[test]
    fn cleanup_on_error_keeps_db_with_recorded_errors() {
        let world = TestWorld::tuned(|c| c.process.cleanup.db_retention = DbRetention::OnError);
        // Materialize the DB and record one error (the on-error count trigger).
        {
            let db = crate::db::Database::open(&world.config.paths.db_path()).expect("open db");
            db.insert_errors(&[crate::db::RecordDraft {
                file_id: None,
                out_tree_id: None,
                phase: crate::db::ErrorPhase::Pipeline(crate::config::PipelinePhase::Hash),
                error: crate::error::FileStatError::general(None, "boom".into()),
                flags: crate::db::flags::ErrorFlags::default(),
            }]).expect("insert error");
        }
        let db_before = world.config.paths.db_path();
        let parent = crate::config::path_parent(&world.config.paths.archive_path);
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup");
        assert_kept_only(Some(db_before), &parent, "test");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed");
    }

    #[test]
    fn cleanup_on_error_drops_db_without_errors() {
        let world = TestWorld::tuned(|c| c.process.cleanup.db_retention = DbRetention::OnError);
        {
            crate::db::Database::open(&world.config.paths.db_path()).expect("open db");
        }
        let db_before = world.config.paths.db_path();
        cleanup_workdir(&world.config, CleanupMode::Archive, false).expect("cleanup");
        assert!(!db_before.is_file(), "on-error with zero recorded errors drops the db");
        assert!(!world.config.paths.work_dir.exists(), "work dir removed");
    }

    #[test]
    fn retained_db_name_is_second_precision_utc() {
        let ts = DateTime::parse_from_rfc3339("2026-11-13T14:20:17.123456789Z")
            .expect("parse")
            .with_timezone(&Utc);
        assert_eq!(
            retained_db_name("backup", ts),
            "2026-11-13T14:20:17Z_backup.sqlite"
        );
    }

    #[test]
    fn sanitized_db_name_replaces_only_colons() {
        assert_eq!(
            sanitized_db_name("2026-11-13T14:20:17Z_backup.sqlite"),
            "2026-11-13T14-20-17Z_backup.sqlite"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_db_file_crosses_devices_by_copying() {
        use std::os::unix::fs::MetadataExt;
        if !Path::new("/dev/shm").is_dir() {
            return;
        }
        let src_dir = tempfile::tempdir().expect("tempdir");
        let dst_dir = tempfile::tempdir_in("/dev/shm").expect("shm tempdir");
        let src_dev = src_dir.path().metadata().expect("src meta").dev();
        let dst_dev = dst_dir.path().metadata().expect("dst meta").dev();
        if src_dev == dst_dev {
            return;
        }

        let src = src_dir.path().join("tar-dedup.sqlite");
        std::fs::write(&src, b"db-bytes").expect("write src");
        let dest = dst_dir.path().join("2026-11-13T14:20:17Z_out.sqlite");

        let moved = move_db_file(&src, dest.clone()).expect("cross-device move");
        assert_eq!(moved, dest);
        assert!(!src.exists(), "source removed after copy");
        assert_eq!(std::fs::read(&dest).expect("read dst"), b"db-bytes");
    }
}
