use crate::archive::ArchiveRTArgs;
use crate::common::batched_stepped_loop;
use crate::common::files::{TimesChanged, warn_if_times_changed};
use crate::config::PipelinePhase;
use crate::db::flags::{ErrorFlags, FileFlag};
use crate::db::types::{FileId, FilePhase, StrippedRecord};
use crate::db::{ErrorPhase, Recorder};
use crate::error::{Error, FileStatError, Result};
use path_clean::PathClean;
use rayon::ThreadPoolBuilder;
use rayon::prelude::*;
use std::mem::take;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Mutex;
use std::{fs, io};

const ERROR_PHASE: ErrorPhase = ErrorPhase::Pipeline(PipelinePhase::Stage);

const EXPECTED_CANONICAL: &str = "stage: Expected only canonical files. \
                            Got wrong file type or non-canonical file";

pub fn run(rt: &ArchiveRTArgs) -> Result<()> {
    // The stage directory should only hold copies we are forced to make
    // (sparsify output). Canonical symlinks are a debug/bypass artifact; the
    // archive reads source paths straight from the DB unless `stage_pass` is on.
    if rt.config.pipeline.stage_pass {
        fs::create_dir_all(rt.config.paths.stage_dir())
            .map_err(|e| Error::io(&rt.config.paths.stage_dir(), e))?;
    }

    let promoted = rt.db.promote_unstageable_files()?;
    rt.progress.inc_global(promoted);
    tracing::info!(promoted, "promoted entries to staged which aren't eligible");

    // Progress across sessions: the workload counts every eligible canonical file
    // (both sparsified pending and already-staged done); the position is the
    // difference, so a resumed run keeps showing prior progress.
    let workload = rt.db.count_all_stage_candidates()?;
    let pending = rt.db.count_files_in_phase(FilePhase::Sparsified)?;
    let done_previous = workload.saturating_sub(pending);
    rt.progress.set_phase_total(workload);
    rt.progress.set_phase_position(done_previous);
    tracing::info!(
        "starting stage: total {workload}, processing {workload}, pending {pending} entries"
    );

    if !rt.config.pipeline.stage_pass {
        let promoted = rt.db.promote_sparsified_to_staged()?;
        rt.progress.inc_global(promoted);
        tracing::info!(
            "stage done: total {workload}, done now {promoted}, done previously {done_previous}, \
             {} error(s); stage pass disabled",
            rt.db.count_errors(Some("stage"))?,
        );
        return Ok(());
    }

    if pending == 0 {
        tracing::info!(
            "stage done: total {workload}, done now 0, done previously {workload}, {} error(s); \
             nothing to do",
            rt.db.count_errors(Some("stage"))?,
        );
        return Ok(());
    }

    let mut recorder = Recorder::new(rt.db, !rt.config.process.no_errors, Some(rt.config.process.auto_flush_limit));
    let pool = ThreadPoolBuilder::new()
        .num_threads(rt.config.process.io_jobs)
        .build()
        .map_err(|e| Error::Other(anyhow::anyhow!("thread pool: {e}")))?;
    let shutdown = rt.shutdown.clone();
    let mut staged: u64 = 0;

    batched_stepped_loop(
        rt.config.process.batch_size,
        || FileId(0),
        |lid: &FileId, batch_size| rt.db.list_files_to_stage_after(lid, batch_size),
        |r: &StrippedRecord| r.id,
        |entries: Vec<StrippedRecord> | {
            let results: Mutex<Vec<std::result::Result<(FileId, Option<TimesChanged>), (FileId, Option<TimesChanged>, Error)>>> =
                Mutex::new(Vec::new());

            let parallel = pool.install(|| {
                entries.par_iter().try_for_each(|record| -> Result<()> {
                    shutdown.check_between_files()?;

                    // Sparse was copied by us, thus has the right rights and is expected to be
                    // present, ...
                    if record.flags.get(FileFlag::HasSparse) {
                        let sparse_name = record.tar_member_name().expect(EXPECTED_CANONICAL);
                        let sparse_path = rt.config.paths.stage_dir().join(sparse_name);
                        debug_assert_check_clean(&sparse_path);
                        // TODO read probe toos?
                        if sparse_path.exists() {
                            results.lock().expect("stage results lock").push(Ok((record.id, None)));
                        } else {
                            results.lock().expect("stage results lock").push(
                                Err((record.id, None, Error::FileStat(FileStatError::Io {
                                    source: io::Error::new(
                                        io::ErrorKind::NotFound, "Path does not exist."),
                                    path: sparse_path}))));
                        }
                        return Ok(())
                    }

                    let source = record.fs_path().to_path_buf();
                    let tar_name = record.tar_member_name().expect(EXPECTED_CANONICAL);
                    let times = Some(warn_if_times_changed(
                        &source,
                        record.mtime,
                        record.atime,
                        record.ctime,
                    ));
                    debug_assert_check_clean(&source);
                    let target = rt.config.paths.stage_dir().join(tar_name);
                    if target.exists() {
                        match fs::remove_file(&target) {
                            Ok(()) => (),
                            Err(e) => {
                                results.lock().expect("stage results lock").push(
                                    Err((record.id, times, Error::copy_io(&target, &e))));
                                return Err(Error::io(&target, e));
                            }
                        }
                    }
                    match symlink(&source, &target) {
                        Ok(()) => {
                            results.lock().expect("stage results lock").push(
                                Ok((record.id, times))
                            );
                            tracing::debug!("staged {}", target.display());
                            Ok(())
                        }
                        Err(e) => {
                            results.lock().expect("stage results lock").push(
                                Err((record.id, times, Error::copy_io(&target, &e))));
                            // Short-circuit the batch: bounds wasted syscalls on a
                            // structural failure (perm / disk full / read-only FS).
                            Err(Error::io(&target, e))
                        }
                    }
                })
            });

            // Main-thread apply only; workers never touch the Database.
            for outcome in take(&mut *results.lock().expect("stage results lock")) {
                match outcome {
                    Ok((id, times)) => {
                        rt.db.set_file_phase(id, FilePhase::Staged)?;
                        if let Some(times) = times {
                            rt.db.or_file_flags(id, times.to_file_flags())?;
                        }
                        staged += 1;
                        rt.progress.inc_both(1);
                    }
                    Err((id, times, err)) => {
                        if let Some(times) = times {
                            rt.db.or_file_flags(id, times.to_file_flags())?;
                        }
                        match err {
                            Error::Interrupted => (),
                            Error::FileStat(fse) => {
                                let cp_err = fse.recreate();
                                recorder.record_file(
                                    id, ERROR_PHASE, fse, ErrorFlags::default(),
                                );
                                return Err(Error::FileStat(cp_err));
                            }
                            other => panic!(
                                "INVARIANT FAILED: stage worker may only return \
                                FileStat/Interrupted. Got: {other} on file {id:?}"
                            ),
                        }
                    }
                }
            }

            match parallel {
                Ok(()) => (),
                Err(Error::Interrupted) => {
                    recorder.flush()?;
                    return Err(Error::Interrupted);   // resumable
                }
                Err(e) => {
                    recorder.flush()?;
                    return Err(e);   // fail-fast to caller
                }
            }
            Ok(())
        }
    )?;

    recorder.flush()?;
    tracing::info!(
        "stage done: total {workload}, done now {staged}, done previously {done_previous}, \
         {} error(s)",
        rt.db.count_errors(Some("stage"))?,
    );
    // Live DB already lives in the flat work dir (`snapshot.sqlite`); tar-writer
    // stages a copy via `.snapshot-for-tar.sqlite` when appending to the archive.
    Ok(())
}

// TODO: Move to comon and replace other callers.
/// Util function that checks that a path is in fact clean.
fn debug_assert_check_clean(path: &Path) {
    let p_dist = path.display();
    debug_assert_eq!(path.to_path_buf(), path.clean(), "INVARIANT ERROR: {p_dist} is not clean.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::flags::FileFlag;
    use crate::db::types::{FileId, FilePhase};
    use crate::test_support::TestWorld;
    use chrono::{DateTime, Utc};
    use nix::unistd::geteuid;
    use rusqlite::named_params;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

     fn stage_pass_world() -> TestWorld {
        TestWorld::tuned(|c| c.pipeline.stage_pass = true)
    }

    impl TestWorld {
        /// The canonical row for `id` as `sparsified`: the exact precondition the
        /// stage list evaluates. Sets the filter columns so the row is eligible.
        fn seed_stage_row(&self, id: FileId) {
            self.db.with_transaction(|conn| {
                let n = conn.execute(
                    "UPDATE files SET phase = 'sparsified', canonical_id = :id, \
                     sha1 = :sha1, include_reason_archive = -1, exclude_reason_archive = 0 \
                     WHERE id = :id",
                    named_params! {
                        ":id": id.0,
                        ":sha1": [7u8; 20].as_slice(),
                    },
                ).expect("seed stage row");
                assert_eq!(n, 1);
                Ok(())
            }).expect("seed stage row tx");
        }

        /// Mark `id` as already staged (prior session) without touching its row
        /// further — the stage phase must leave it alone.
        fn errors_for(&self, id: FileId) -> Vec<crate::db::ErrorRecord> {
            self.db.get_records_by_file_id(id).expect("get records")
        }
    }

    #[test]
    fn run_aborts_when_stage_dir_uncreatable() {
        let world = stage_pass_world();
        let id = world.add_file(format!("a.bin").as_str(), &[1u8; 8][..]);
        world.seed_stage_row(id);
        // Replace the (auto-created) stage dir with a regular file so
        // `create_dir_all` in run() fails before anything else.
        fs::remove_dir_all(&world.config.paths.work_dir).expect("remove stage dir");
        fs::write(&world.config.paths.work_dir, &[0u8; 1][..]).expect("write blocker");

        let res = run(&world.rt());
        assert!(matches!(res, Err(Error::FileStat(_))));
        if let Err(Error::FileStat(fse)) = res {
            assert_eq!(fse.io_path(), Some(world.config.paths.work_dir.clone()));
        }
        // Nothing was staged and no phase advanced.
        assert_eq!(world.phase(id), FilePhase::Sparsified);
        assert!(world.errors_for(id).is_empty());
    }

    #[test]
    fn run_default_is_db_only_and_creates_no_stage_link() {
        let world = TestWorld::new();
        let id = world.add_file(format!("a.bin").as_str(), &[1u8; 8][..]);
        world.seed_stage_row(id);

        run(&world.rt()).expect("run ok");

        assert_eq!(world.phase(id), FilePhase::Staged);
        assert!(!world.target_path(id).exists(), "no canonical symlink by default");
        assert!(world.errors_for(id).is_empty());
    }

    #[test]
    fn run_with_no_pending_returns_ok() {
        let world = stage_pass_world();
        let id = world.add_file(format!("a.bin").as_str(), &[1u8; 8][..]);
        world.seed_stage_row(id);
        world.seed_staged_row(id);   // nothing left sparsified

        run(&world.rt()).expect("run ok");

        assert_eq!(world.phase(id), FilePhase::Staged);
        assert!(world.errors_for(id).is_empty());
    }

    #[test]
    fn run_retains_progress_and_does_not_redo_work() {
        let world = stage_pass_world();
        let mut pre_staged = Vec::<FileId>::new();
        for i in [1, 2] {
            let id = world.add_file(format!("pre{i}.bin").as_str(), &[i as u8; 64][..]);
            world.seed_stage_row(id);
            world.seed_staged_row(id);
            world.place_symlink(id);
            pre_staged.push(id);
        }
        let mut sparsified = Vec::<FileId>::new();
        for n in [1, 2, 3, 4] {
            let id = world.add_file(format!("f{n}.bin").as_str(), &[n as u8; 64][..]);
            world.seed_stage_row(id);
            sparsified.push(id);
        }
        // Capture each pre-staged symlink's target before the run.
        let mut pre_targets = Vec::<PathBuf>::new();
        for id in pre_staged.iter() {
            let target = world.target_path(*id);
            pre_targets.push(fs::read_link(&target).expect("read pre-staged link"));
        }

        // Session 1 stages only the 4 pending rows; the 2 pre-staged rows are
        // untouched (progress retention).
        run(&world.rt()).expect("run 1");

        for id in sparsified {
            assert_eq!(world.phase(id), FilePhase::Staged);
            assert!(world.target_path(id).is_symlink());
            assert!(world.errors_for(id).is_empty());
        }
        for (i, id) in pre_staged.iter().enumerate() {
            assert_eq!(world.phase(*id), FilePhase::Staged);
            // The pre-staged links were not recreated: identical targets.
            let target = world.target_path(*id);
            assert_eq!(fs::read_link(&target).expect("read link"), pre_targets[i]);
        }
        assert_eq!(world.db.count_files_in_phase(FilePhase::Sparsified).expect("count"), 0);
        assert_eq!(world.db.count_files_in_phase(FilePhase::Staged).expect("count"), 6);

        // Session 2 is a no-op: nothing left to do, nothing redone.
        run(&world.rt()).expect("run 2");
        assert_eq!(world.db.count_files_in_phase(FilePhase::Sparsified).expect("count"), 0);
        assert_eq!(world.db.count_files_in_phase(FilePhase::Staged).expect("count"), 6);
    }

    #[test]
    fn run_detects_and_stores_mtime_change() {
        let world = stage_pass_world();
        let stale = DateTime::from_timestamp(Utc::now().timestamp() - 3600, 0).expect("stale");
        let id = world.add_file_recorded("a.bin", &[7u8; 64], Some(stale), None, None);
        world.seed_stage_row(id);

        run(&world.rt()).expect("run ok");

        assert_eq!(world.phase(id), FilePhase::Staged);
        assert!(world.flag(id, FileFlag::MtimeChanged));
        assert!(world.target_path(id).is_symlink());
    }

    #[test]
    fn run_removes_stale_target_and_stages() {
        let world = stage_pass_world();
        let id = world.add_file(format!("a.bin").as_str(), &[1u8; 8][..]);
        world.seed_stage_row(id);
        // A stale non-symlink at the target (e.g. leftover from an interrupted run).
        let target = world.target_path(id);
        std::fs::write(&target, &[2u8; 3][..]).expect("write stale target");

        run(&world.rt()).expect("run ok");

        assert!(target.is_symlink());
        let rec = world.record(id);
        assert_eq!(fs::read_link(&target).expect("read link"), rec.fs_path());
        assert_eq!(world.phase(id), FilePhase::Staged);
        assert!(world.errors_for(id).is_empty());
    }

    #[test]
    fn run_target_removal_failure_aborts_and_prevents_further_staging() {
        let world = stage_pass_world();
        let mut ids = Vec::<FileId>::new();
        for (n, byte) in [(1, 10), (2, 20), (3, 30)] {
            let id = world.add_file(format!("f{n}.bin").as_str(), &[byte; 64][..]);
            world.seed_stage_row(id);
            ids.push(id);
        }
        // Unremovable stale target on the middle file: an empty directory cannot
        // be `unlink`ed.
        let middle = ids[1];
        let dir = world.target_path(middle);
        fs::create_dir_all(&dir).expect("create blocking dir");

        let res = run(&world.rt());
        assert!(matches!(res, Err(Error::FileStat(_))));

        // The failing middle file is recorded (Stage error) and stays sparsified.
        let records = world.errors_for(middle);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].file_id, Some(middle));
        assert_eq!(records[0].phase, ErrorPhase::Pipeline(PipelinePhase::Stage));
        assert_eq!(world.phase(middle), FilePhase::Sparsified);
        // Strict tail assertion: ids after the failing one were never staged.
        assert_eq!(world.phase(ids[0]), FilePhase::Staged);
        assert_eq!(world.phase(ids[2]), FilePhase::Sparsified);
    }

    #[test]
    fn run_symlink_failure_recovers_without_reset() {
        if geteuid().is_root() {
            return;   // chmod 0555 does not block root
        }
        let world = stage_pass_world();
        let id = world.add_file(format!("a.bin").as_str(), &[1u8; 8][..]);
        world.seed_stage_row(id);

        // Read-only stage dir: `symlink` fails, no flag/phase mutation occurs.
        std::fs::set_permissions(
            &world.config.paths.work_dir,
            std::fs::Permissions::from_mode(0o555),
        ).expect("chmod 0555");
        let res = run(&world.rt());
        std::fs::set_permissions(
            &world.config.paths.work_dir,
            std::fs::Permissions::from_mode(0o755),
        ).expect("chmod back 0755");

        assert!(matches!(res, Err(Error::FileStat(_))));
        assert_eq!(world.phase(id), FilePhase::Sparsified);
        assert!(!world.flag(id, FileFlag::MtimeChanged));
        let records = world.errors_for(id);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phase, ErrorPhase::Pipeline(PipelinePhase::Stage));
        // No symlink was created by the failed attempt.
        assert_ne!(world.target_path(id).is_symlink(), true);

        // Fix the problem, run again: no reset needed, the row is re-staged.
        run(&world.rt()).expect("rerun ok");
        assert_eq!(world.phase(id), FilePhase::Staged);
        assert!(world.target_path(id).is_symlink());
    }

    #[test]
    fn run_stages_a_dozen_and_updates_db() {
        let world = stage_pass_world();
        let mut ids = Vec::<FileId>::new();
        for n in 0..12 {
            let id = world.add_file(format!("f{n}.bin").as_str(), &[n as u8; 64][..]);
            world.seed_stage_row(id);
            ids.push(id);
        }

        run(&world.rt()).expect("run ok");

        for id in ids {
            assert_eq!(world.phase(id), FilePhase::Staged);
            let target = world.target_path(id);
            assert!(target.is_symlink());
            let rec = world.record(id);
            assert_eq!(fs::read_link(&target).expect("read link"), rec.fs_path());
            assert!(world.errors_for(id).is_empty());
        }
        assert_eq!(world.db.count_files_in_phase(FilePhase::Sparsified).expect("count"), 0);
        assert_eq!(world.db.count_files_in_phase(FilePhase::Staged).expect("count"), 12);
    }
}