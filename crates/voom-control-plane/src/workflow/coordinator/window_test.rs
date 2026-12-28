use voom_core::{JobId, StorageRootId};
use voom_store::repo::execution::workflow_summaries::UnfinishedFile;
use voom_worker_protocol::{OriginalSwapResult, StorageSpaceReport};

use crate::cases::cp;
use crate::cases::media::check_original::tests::run;
use crate::cases::media::original_swaps::tests::{CONVERTED, Library, ORIGINAL};
use crate::cases::media::quality_in_run::tests::scoring;
use crate::cases::media::score_quality::tests::{scoring_worker, store};
use crate::cases::policy::compliance::{
    ComplianceExecuteData, ComplianceExecuteError, ComplianceExecutionOptions,
};

use crate::workflow::coordinator::PhaseLoopInputs;
use crate::workflow::coordinator::finalize::tests::seed_committed_ticket_evidence;
use crate::workflow::coordinator::run_starts_for_files;
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn cancelled_sliding_job_admits_no_pending_files() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(
        &cp,
        "/lib/cancelled/movie.mkv",
        "hash-cancelled",
        reprobe_payload("h264"),
    )
    .await;
    let file = phase_file(&cp, version, "movie").await;
    let policy = cp
        .create_policy_document(
            "cancelled-window",
            "policy \"cancelled window\" {\n  phase inspect {}\n}\n",
        )
        .await
        .unwrap();
    let input = cp
        .create_policy_input_set(file_draft(
            "cancelled-window",
            std::slice::from_ref(&file.snapshot),
        ))
        .await
        .unwrap();
    let (_, prepared) = cp
        .prepare_phase_barrier_run_inputs(policy.version.id, input.id, false)
        .await
        .unwrap();
    let starts = run_starts_for_files(&prepared.files);
    let options = ComplianceExecutionOptions::default();
    let (job, _) = cp
        .open_sliding_file_job(&starts, Vec::new(), Vec::new(), &prepared.files, 4)
        .await
        .unwrap();
    cp.cancel_job(job.id, "operator cancelled sliding run".to_owned(), T0)
        .await
        .unwrap();

    let runtimes = crate::workflow::WorkerRuntimeRegistry::new();
    let result = cp
        .run_sliding_file_window(
            PhaseLoopInputs {
                job_id: job.id,
                policy: prepared.policy,
                context: prepared.context,
                base_draft: prepared.base_draft,
                files: prepared.files,
                seed_file_phases: Vec::new(),
                options,
                runtimes,
            },
            None,
        )
        .await;
    let error = cp
        .finish_phase_barrier_job(job.id, result)
        .await
        .unwrap_err();

    assert_eq!(error.source.code(), "USER_CANCELLATION");
    let progress = cp
        .workflow_progress()
        .file_progress_for_job(job.id)
        .await
        .unwrap();
    assert_eq!(progress[0].state.as_str(), "pending");
    assert_eq!(job_state(&cp, job.id).await, "cancelled");
    assert!(
        cp.workflow_summaries()
            .file_phases_for_job(job.id)
            .await
            .unwrap()
            .is_empty()
    );
}

struct Run {
    library: Library,
    policy: voom_core::PolicyVersionId,
    input: voom_core::PolicyInputSetId,
    folder: tempfile::TempDir,
}

impl Run {
    /// A run over the original of a library file that has a converted file. It finds nothing left
    /// to convert.
    async fn new() -> Self {
        Self::over(Library::new().await).await
    }

    async fn over(library: Library) -> Self {
        let policy = "policy \"nothing to do\" { phase inspect {} }";
        Self::with(library, ("nothing-to-do", policy), &reprobe_payload("h264")).await
    }

    async fn with(
        library: Library,
        (slug, policy): (&str, &str),
        facts: &serde_json::Value,
    ) -> Self {
        let cp = &library.cp;
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("out")).unwrap();
        for name in ["Film.avi", "Film.mkv", "out/Film-1.mkv"] {
            std::fs::write(folder.path().join(name), name).unwrap();
        }
        sqlx::query("UPDATE library_roots SET provider_locator = ?")
            .bind(folder.path().canonicalize().unwrap().to_str().unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let snapshots = "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
                         VALUES (91, 1, '2026-01-01T00:00:00Z', '{}')";
        run(cp, snapshots).await;
        sqlx::query("UPDATE media_snapshots SET payload = ?")
            .bind(facts.to_string())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let policy = cp.create_policy_document(slug, policy).await.unwrap();
        let original = latest_snapshot(cp, ORIGINAL).await;
        let input = cp
            .create_policy_input_set(file_draft("film", &[original]))
            .await
            .unwrap();
        Self {
            policy: policy.version.id,
            input: input.id,
            library,
            folder,
        }
    }

    /// Options that resume a job. It was interrupted after its first phase had made a converted file.
    async fn resuming(&self) -> ComplianceExecutionOptions {
        let cp = &self.library.cp;
        let job = self
            .execute(ComplianceExecutionOptions::default())
            .await
            .unwrap()
            .summary
            .job_id;
        run(cp, "UPDATE jobs SET state = 'open' WHERE id > 90").await;
        let made = seed_committed_ticket_evidence(cp, JobId(job), ORIGINAL, "Film").await;
        let [converted] = &self.library.live(made.version_id).await[..] else {
            unreachable!("one location");
        };
        let converted = self.folder.path().join(converted);
        std::fs::create_dir_all(converted.parent().unwrap()).unwrap();
        std::fs::write(converted, "converted").unwrap();
        let interrupted = format!(
            "DELETE FROM workflow_file_phase_summaries WHERE job_id = {job} AND phase_ordinal > 0; \
             UPDATE workflow_file_phase_summaries SET outcome = 'committed', \
                 produced_file_version_id = {}, produced_file_location_id = {}, \
                 reprobe_snapshot_id = {}, artifact_handle_id = {}, \
                 ticket_ids = '[{}]' WHERE job_id = {job}; \
             UPDATE workflow_file_progress SET state = 'active', terminal_at = NULL, \
                 next_phase_ordinal = 1 WHERE job_id = {job}; \
             UPDATE jobs SET state = 'failed' WHERE id > 90",
            made.version_id,
            made.location_id,
            made.snapshot_id,
            made.artifact_handle_id,
            made.ticket_id
        );
        sqlx::raw_sql(&interrupted)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        ComplianceExecutionOptions {
            prior_job_id: Some(JobId(job)),
            ..replacing()
        }
    }

    async fn execute(
        &self,
        options: ComplianceExecutionOptions,
    ) -> Result<ComplianceExecuteData, ComplianceExecuteError> {
        self.library
            .cp
            .execute_compliance_policy_with_options(self.policy, self.input, options)
            .await
    }
}

fn replacing() -> ComplianceExecutionOptions {
    ComplianceExecutionOptions {
        replace_originals: true,
        ..ComplianceExecutionOptions::default()
    }
}

#[tokio::test]
async fn a_run_replaces_the_original_of_each_finished_file_once() {
    let run_ = Run::new().await;
    let library = &run_.library;
    let unasked = run_.execute(ComplianceExecutionOptions::default()).await;
    assert_eq!(unasked.unwrap().replacements, []);
    // An earlier job made the converted file, and this run does not.
    let other = run_.execute(replacing()).await;
    assert_eq!(other.unwrap().replacements, []);
    assert_eq!(library.cp.list_original_swaps().await.unwrap(), []);

    let interrupted = run_.resuming().await;
    let runs = async {
        let first = run_.execute(interrupted).await.unwrap();
        // The input still names the original, which is not in the library any more.
        let second = run_.execute(replacing()).await.unwrap();
        let resumed = run_
            .execute(ComplianceExecutionOptions {
                prior_job_id: Some(JobId(second.summary.job_id)),
                ..replacing()
            })
            .await
            .unwrap();
        (first, second, resumed)
    };
    let (first, second, resumed) = tokio::select! {
        done = runs => done,
        () = library.obliging_agent() => unreachable!(),
    };
    assert_eq!(first.replacements.len(), 1);
    let moved = &first.replacements[0];
    assert_eq!(moved.error, None);
    assert_eq!(moved.replacement.as_ref().unwrap().state, "held");
    // The converted file of the earlier job stays where it was.
    assert_eq!(library.live(CONVERTED).await, ["out/Film-1.mkv"]);
    let made = first.file_phases[0].produced_file_version_id.unwrap();
    let title = library.live(voom_core::FileVersionId(made)).await;
    assert_eq!(title.len(), 1);
    assert!(title[0].starts_with("Film"), "{title:?}");
    assert_eq!(second.replacements, []);
    assert_eq!(resumed.replacements, []);
    let branches = [&first, &second].map(|data| data.file_phases[0].branch_id.clone());
    assert_eq!(branches[0], branches[1]);
}

/// Issue #1341: the new run counted the film as `skipped`, and nothing said that phases are missing.
#[tokio::test]
async fn a_new_run_names_the_files_that_an_earlier_job_left_half_finished() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    // An earlier job got through all phases with the present version.
    let finished = run_.execute(ComplianceExecutionOptions::default()).await;
    assert_eq!(finished.unwrap().unfinished, []);

    let interrupted = run_.resuming().await;
    let earlier = interrupted.prior_job_id.unwrap();
    let made: i64 = sqlx::query_scalar(
        "SELECT produced_file_version_id FROM workflow_file_phase_summaries WHERE job_id = ? \
         AND phase_ordinal = 0",
    )
    .bind(i64::try_from(earlier.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    let expected = |branch: &str| UnfinishedFile {
        branch_id: branch.to_owned(),
        file_version_id: voom_core::FileVersionId(u64::try_from(made).unwrap()),
        unfinished_job_id: earlier,
    };
    // The second new run does not take the first one for the job to go on with.
    for _ in 0..2 {
        let data = run_
            .execute(ComplianceExecutionOptions::default())
            .await
            .unwrap();
        let branch = data.file_phases[0].branch_id.clone();
        assert_eq!(data.unfinished, [expected(&branch)]);
    }

    // The policy blocked the file, which no resume changes. Then a step failed.
    let set = |outcome: &str, tickets: &str| {
        format!(
            "UPDATE workflow_file_progress SET state = 'terminal', terminal_at = admitted_at \
                 WHERE job_id = {earlier}; \
             INSERT OR REPLACE INTO workflow_file_phase_summaries \
                 (job_id, phase_ordinal, branch_id, outcome, ticket_ids, created_at) \
             SELECT job_id, 1, branch_id, '{outcome}', {tickets}, created_at \
                 FROM workflow_file_phase_summaries WHERE job_id = {earlier} AND phase_ordinal = 0"
        )
    };
    for (outcome, tickets, is_named) in [
        ("blocked", "'[]'", false),
        ("blocked", "ticket_ids", true),
        ("skipped", "'[]'", false),
    ] {
        sqlx::raw_sql(&set(outcome, tickets))
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        let data = run_
            .execute(ComplianceExecutionOptions::default())
            .await
            .unwrap();
        let named = !data.unfinished.is_empty();
        assert_eq!(named, is_named, "{outcome} {tickets}");
    }
}

/// Issue #1341: a resume finishes the file, also if the missing phases have nothing to do.
#[tokio::test]
async fn a_resumed_file_is_no_longer_half_finished() {
    let run_ = Run::new().await;
    let interrupted = ComplianceExecutionOptions {
        replace_originals: false,
        ..run_.resuming().await
    };
    let mut data = run_.execute(interrupted).await.unwrap();
    assert_eq!(data.unfinished, []);
    for _ in 0..2 {
        data = run_
            .execute(ComplianceExecutionOptions::default())
            .await
            .unwrap();
        assert_eq!(data.unfinished, []);
    }

    // The resume was interrupted too: it is the job to go on with.
    let resume: i64 = sqlx::query_scalar("SELECT MAX(job_id) FROM workflow_file_run_history")
        .fetch_one(run_.library.cp.pool_for_test())
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "UPDATE workflow_file_progress SET state = 'active', terminal_at = NULL WHERE job_id = {resume}"
    ))
    .execute(run_.library.cp.pool_for_test())
    .await
    .unwrap();
    let repo = run_.library.cp.workflow_summaries();
    let job = JobId(data.summary.job_id);
    let [named] = &repo.unfinished_files_for_job(job).await.unwrap()[..] else {
        unreachable!("one file");
    };
    assert_eq!(i64::try_from(named.unfinished_job_id.0).unwrap(), resume);
    let no_such_job = repo.unfinished_files_for_job(JobId(job.0 + 1)).await;
    assert_eq!(no_such_job.unwrap(), []);

    // A new run that did something with the file takes over.
    sqlx::raw_sql(&format!(
        "UPDATE workflow_file_phase_summaries SET outcome = 'blocked' WHERE job_id = {}",
        job.0
    ))
    .execute(run_.library.cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(repo.unfinished_files_for_job(job).await.unwrap(), []);
}

/// A resume that left a file out cannot go on with it, also when the lost version is there again.
#[tokio::test]
async fn a_resume_that_left_a_file_out_is_not_the_job_to_resume() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    let interrupted = ComplianceExecutionOptions {
        replace_originals: false,
        ..run_.resuming().await
    };
    let earlier = interrupted.prior_job_id.unwrap();
    let lose = "UPDATE file_versions SET retired_at = created_at WHERE id = \
                (SELECT MAX(id) FROM file_versions)";
    run(cp, lose).await;
    run_.execute(interrupted.clone()).await.unwrap_err();
    let find = "UPDATE file_versions SET retired_at = NULL";
    run(cp, find).await;

    let data = run_.execute(ComplianceExecutionOptions::default()).await;
    let [named] = &data.unwrap().unfinished[..] else {
        unreachable!("one file");
    };
    assert_eq!(named.unfinished_job_id, earlier);
    let resumed = run_.execute(interrupted).await.unwrap();
    assert_eq!(resumed.unfinished, []);
}

/// The list names the version that a new run works on. A resume keeps the version that it last knew.
#[tokio::test]
async fn a_version_that_another_job_has_replaced_is_not_named() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    run_.resuming().await;
    // A new run finds the half-finished version, and stops before it is done with the file.
    let stopped = run_
        .execute(ComplianceExecutionOptions::default())
        .await
        .unwrap();
    assert_eq!(stopped.unfinished.len(), 1);
    let stopped = JobId(stopped.summary.job_id);
    let stop = format!(
        "UPDATE workflow_file_progress SET state = 'active', terminal_at = NULL \
             WHERE job_id = {stopped}; \
         UPDATE jobs SET state = 'failed' WHERE id = {stopped}"
    );
    sqlx::raw_sql(&stop)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    // A later run converts the file again.
    let newer = "INSERT INTO file_versions (file_asset_id, content_hash, size_bytes, produced_by, \
                     produced_from_version_id, created_at) \
                 SELECT file_asset_id, 'newer', size_bytes, 'transcode', id, created_at \
                     FROM file_versions ORDER BY id DESC LIMIT 1; \
                 INSERT INTO media_snapshots (file_version_id, probed_at, payload) \
                 SELECT last_insert_rowid(), probed_at, payload FROM media_snapshots LIMIT 1";
    sqlx::raw_sql(newer)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let later = run_.execute(ComplianceExecutionOptions::default()).await;
    let later = later.unwrap().summary.job_id;
    let converted = format!(
        "UPDATE workflow_file_phase_summaries SET outcome = 'committed', \
             (produced_file_version_id, produced_file_location_id, artifact_handle_id, \
              reprobe_snapshot_id) = (SELECT MAX(file_versions.id), made.produced_file_location_id, \
                  made.artifact_handle_id, made.reprobe_snapshot_id \
                  FROM file_versions, (SELECT * FROM workflow_file_phase_summaries \
                      WHERE outcome = 'committed' LIMIT 1) made) \
             WHERE job_id = {later}"
    );
    sqlx::raw_sql(&converted)
        .execute(cp.pool_for_test())
        .await
        .unwrap();

    let resume = ComplianceExecutionOptions {
        prior_job_id: Some(stopped),
        ..ComplianceExecutionOptions::default()
    };
    let unfinished = match run_.execute(resume).await {
        Ok(data) => data.unfinished,
        Err(error) => error.partial.unwrap().unfinished,
    };
    assert_eq!(unfinished, []);
}

/// Issue #1339: the interrupted job stayed open, and nothing replaced the originals of the files
/// that it had finished.
#[tokio::test]
async fn a_resume_ends_the_interrupted_job_and_replaces_the_originals_of_its_finished_files() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    let interrupted = ComplianceExecutionOptions {
        replace_originals: false,
        ..run_.resuming().await
    };
    let prior = interrupted.prior_job_id.unwrap();
    let finished = format!(
        "UPDATE workflow_file_progress SET state = 'terminal', terminal_at = \
             '2026-01-01T00:00:00Z' WHERE job_id = {prior}; \
         UPDATE jobs SET state = 'open' WHERE id = {prior}"
    );
    sqlx::raw_sql(&finished)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let refused = ComplianceExecutionOptions {
        max_in_flight_files: 1,
        ..interrupted.clone()
    };
    run_.execute(refused).await.unwrap_err();
    assert_eq!(job_state(cp, prior).await, "open");

    // The prior job ends only together with the start of the new one.
    let jobs = jobs_ever(cp).await;
    // A connection that still has the old schema refuses a second trigger with the same name.
    for (name, table) in [
        ("fail_start", "workflow_file_run_starts"),
        ("fail_cancel", "events WHEN NEW.kind = 'job.cancelled'"),
    ] {
        let fail = format!(
            "CREATE TRIGGER {name} BEFORE INSERT ON {table} \
             BEGIN SELECT RAISE(ABORT, 'no space'); END"
        );
        sqlx::raw_sql(&fail)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        run_.execute(interrupted.clone()).await.unwrap_err();
        sqlx::raw_sql(&format!("DROP TRIGGER {name}"))
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(job_state(cp, prior).await, "open");
        assert_eq!(jobs_ever(cp).await, jobs);
    }

    let unasked = run_.execute(interrupted).await.unwrap();
    assert_eq!(unasked.replacements, []);
    assert_eq!(job_state(cp, prior).await, "cancelled");
    let next = JobId(unasked.summary.job_id);
    assert!(was_finished_at_start(cp, next).await);
    let reason: String = sqlx::query_scalar(
        "SELECT json_extract(payload, '$.reason') FROM events WHERE kind = 'job.cancelled'",
    )
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(reason, format!("continued by job {next}"));

    // The resume was interrupted before it came to a file that needed only its delivery.
    let waiting = format!(
        "UPDATE workflow_file_progress SET state = 'pending', admitted_at = NULL, \
             terminal_at = NULL WHERE job_id = {next}"
    );
    sqlx::raw_sql(&waiting)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    let again = ComplianceExecutionOptions {
        prior_job_id: Some(next),
        ..ComplianceExecutionOptions::default()
    };
    let again = run_.execute(again).await.unwrap();
    assert_eq!(job_state(cp, next).await, "succeeded");
    let next = JobId(again.summary.job_id);

    // Nothing is delivered again, so a converted file that is not there does not matter.
    let made = unasked.file_phases[0].produced_file_version_id.unwrap();
    let converted = run_.library.live(voom_core::FileVersionId(made)).await;
    std::fs::remove_file(run_.folder.path().join(&converted[0])).unwrap();
    let runs = async {
        let options = ComplianceExecutionOptions {
            prior_job_id: Some(next),
            ..replacing()
        };
        let first = run_.execute(options).await.unwrap();
        let options = ComplianceExecutionOptions {
            prior_job_id: Some(JobId(first.summary.job_id)),
            ..replacing()
        };
        (first, run_.execute(options).await.unwrap())
    };
    let (first, second) = tokio::select! {
        done = runs => done,
        () = run_.library.obliging_agent() => unreachable!(),
    };
    assert_eq!(first.replacements.len(), 1);
    let moved = &first.replacements[0];
    assert_eq!(moved.error, None);
    assert_eq!(moved.replacement.as_ref().unwrap().state, "held");
    assert!(was_finished_at_start(cp, JobId(first.summary.job_id)).await);
    assert_eq!(second.replacements, []);
    assert!(was_finished_at_start(cp, JobId(second.summary.job_id)).await);
}

async fn jobs_ever(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

/// Issue #1339: such a run ended with an internal conflict and without the list of replacements.
#[tokio::test]
async fn a_resume_that_is_cancelled_while_it_replaces_originals_says_so() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    let options = run_.resuming().await;
    let prior = options.prior_job_id.unwrap();
    let finished = format!(
        "UPDATE workflow_file_progress SET state = 'terminal', terminal_at = admitted_at \
         WHERE job_id = {prior}"
    );
    sqlx::raw_sql(&finished)
        .execute(cp.pool_for_test())
        .await
        .unwrap();
    // No agent answers, so the replacement waits until the job is cancelled.
    let cancel = async {
        loop {
            let open: Option<i64> =
                sqlx::query_scalar("SELECT id FROM jobs WHERE state = 'open' AND id > ?")
                    .bind(i64::try_from(prior.0).unwrap())
                    .fetch_optional(cp.pool_for_test())
                    .await
                    .unwrap();
            if let Some(job) = open {
                let job = JobId(u64::try_from(job).unwrap());
                return cp.cancel_job(job, "enough".to_owned(), T0).await.unwrap();
            }
            tokio::task::yield_now().await;
        }
    };
    let (ended, _) = tokio::join!(run_.execute(options), cancel);
    let error = ended.unwrap_err();
    assert_eq!(error.source.code(), "USER_CANCELLATION");
    let partial = error.partial.unwrap();
    assert_eq!(partial.file_phases.len(), 1);
    let [moved] = &partial.replacements[..] else {
        unreachable!("{:?}", partial.replacements);
    };
    assert_eq!(moved.replacement, None);
}

async fn was_finished_at_start(cp: &crate::ControlPlane, job: JobId) -> bool {
    sqlx::query_scalar(
        "SELECT progress.terminal_at = jobs.created_at FROM workflow_file_progress progress \
         JOIN jobs ON jobs.id = progress.job_id WHERE jobs.id = ?",
    )
    .bind(i64::try_from(job.0).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap()
}

#[tokio::test]
async fn an_original_that_cannot_be_replaced_does_not_fail_the_run() {
    let run_ = Run::new().await;
    run_.library.lock().await.unwrap();
    let data = run_.execute(run_.resuming().await).await.unwrap();
    let [moved] = data.replacements.as_slice() else {
        unreachable!("{:?}", data.replacements);
    };
    assert_eq!(moved.replacement, None);
    assert_eq!(moved.error.as_ref().unwrap().code, "BLOCKED_BY_USE_LEASE");
}

#[tokio::test]
async fn an_original_stays_when_a_phase_of_its_file_was_blocked() {
    let policy = "policy \"blocked later\" { phase inspect {} \
                  phase container { container mkv } }";
    let library = Library::new().await;
    let run_ = Run::with(
        library,
        ("blocked-later", policy),
        &payload_without_container(),
    )
    .await;
    let data = run_.execute(run_.resuming().await).await.unwrap();
    let outcomes = data.file_phases.iter().map(|phase| phase.outcome);
    assert_eq!(outcomes.collect::<Vec<_>>(), ["committed", "blocked"]);
    assert_eq!(data.replacements, []);
    let resumed = ComplianceExecutionOptions {
        prior_job_id: Some(JobId(data.summary.job_id)),
        ..replacing()
    };
    let resumed = run_.execute(resumed).await.unwrap();
    assert_eq!(resumed.replacements, []);
    let job = JobId(resumed.summary.job_id);
    assert!(was_finished_at_start(&run_.library.cp, job).await);
    assert_eq!(run_.library.cp.list_original_swaps().await.unwrap(), []);
}

#[tokio::test]
async fn a_run_stops_when_the_storage_of_its_output_folder_is_low() {
    let run_ = Run::new().await;
    let library = &run_.library;
    let output = tempfile::tempdir().unwrap();
    let locator = output.path().canonicalize().unwrap();
    let locator = locator.to_str().unwrap();
    let copy = format!(
        "CREATE TEMP TABLE copied AS SELECT * FROM library_roots; \
         UPDATE copied SET id = 5, provider_locator = '{locator}', display_locator = '{locator}'; \
         INSERT INTO library_roots SELECT * FROM copied; DROP TABLE copied"
    );
    sqlx::raw_sql(&copy)
        .execute(library.cp.pool_for_test())
        .await
        .unwrap();
    let full = StorageSpaceReport {
        storage_root_id: StorageRootId(5),
        total_bytes: 1000,
        free_bytes: 0,
    };
    library.poll(vec![full]).await;
    run_.execute(ComplianceExecutionOptions::default())
        .await
        .unwrap();
    let options = ComplianceExecutionOptions {
        output_dir: Some(output.path().join("films")),
        ..ComplianceExecutionOptions::default()
    };
    let error = run_.execute(options).await.unwrap_err();
    let why = error.source.to_string();
    assert!(why.contains(locator), "{why}");
}

#[tokio::test]
async fn a_run_does_not_wait_for_a_replacement_after_its_job_ended() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    let interrupted = run_.resuming().await;
    let cancel = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            // The check of the converted file is requested, and no agent does it.
            let sql = "SELECT COUNT(*) FROM tickets WHERE kind LIKE '%check%'";
            let checks: i64 = sqlx::query_scalar(sql)
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
            if checks > 0 {
                let job = latest_open_job(cp).await;
                cp.cancel_job(job, "enough".to_owned(), T0).await.unwrap();
                return std::future::pending::<()>().await;
            }
        }
    };
    let result = tokio::select! {
        result = run_.execute(interrupted) => result,
        () = cancel => unreachable!(),
    };
    let error = result.unwrap_err();
    assert_eq!(error.source.code(), "USER_CANCELLATION");
    let replacements = error.partial.unwrap().replacements;
    let reason = &replacements[0].error.as_ref().unwrap().message;
    assert!(reason.contains("voom original replace --job"), "{reason}");
}

async fn latest_open_job(cp: &crate::ControlPlane) -> JobId {
    let sql = "SELECT MAX(id) FROM jobs WHERE state = 'open' AND id IN \
               (SELECT job_id FROM workflow_file_run_starts)";
    let id: i64 = sqlx::query_scalar(sql)
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    JobId(id.unsigned_abs())
}

#[tokio::test]
async fn a_run_that_cannot_hold_originals_does_not_start() {
    let run_ = Run::new().await;
    let cp = &run_.library.cp;
    run(cp, "UPDATE library_roots SET hold_originals_days = NULL").await;
    let error = run_.execute(replacing()).await.unwrap_err();
    assert_eq!(error.source.code(), "CONFIG_INVALID");
    let why = error.source.to_string();
    assert!(why.contains("--hold-originals-days"), "{why}");
    assert!(error.partial.is_none());
    run_.execute(ComplianceExecutionOptions::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_run_stops_when_storage_is_low_and_can_be_resumed() {
    let run_ = Run::new().await;
    let library = &run_.library;
    library.has_free(49).await;
    let error = run_
        .execute(ComplianceExecutionOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.source.code(), "POLICY_EXECUTION_ERROR");
    let job = error.partial.unwrap().summary.job_id;
    let why = error.source.to_string();
    for part in [
        "has 49.0 of 1000.0 GB free",
        "1 files were not started",
        &format!("--resume-job-id {job}"),
    ] {
        assert!(why.contains(part), "{why}");
    }

    library.has_free(50).await;
    let resumed = run_
        .execute(ComplianceExecutionOptions {
            prior_job_id: Some(JobId(job)),
            ..ComplianceExecutionOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(resumed.file_phases.len(), 1);
}

#[tokio::test]
async fn a_run_deletes_due_files_and_waits_for_the_space() {
    let library = Library::new().await;
    library.replaced().await;
    let run_ = Run::over(library).await;
    let library = &run_.library;
    library.has_free(10).await;
    let agent = async {
        // Nothing asked for a deletion before the run.
        while library.poll(Vec::new()).await.deletion.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let task = library.poll(Vec::new()).await.deletion.unwrap();
        library
            .report_for(task.swap_id, task.epoch, OriginalSwapResult::Done)
            .await
            .unwrap();
        library.has_free(80).await;
        std::future::pending::<()>().await;
    };
    tokio::select! {
        result = run_.execute(ComplianceExecutionOptions::default()) => result.unwrap(),
        () = agent => unreachable!(),
    };
    let swaps = library.cp.list_original_swaps().await.unwrap();
    assert_eq!(swaps[0].state, "deleted");
}

#[tokio::test]
async fn a_run_scores_its_converted_files_and_names_the_bad_ones() {
    let library = Library::new().await;
    scoring_worker(&library.cp, 5, &["vmaf"]).await;
    let policy = scoring("require vmaf.average >= 93");
    let run_ = Run::with(library, ("p", &policy), &reprobe_payload("h264")).await;
    let cp = &run_.library.cp;
    let agent = async {
        let ticket = loop {
            let waiting = "SELECT MAX(ticket_id) FROM quality_check_scorers";
            let waiting: Option<i64> = sqlx::query_scalar(waiting)
                .fetch_one(cp.pool_for_test())
                .await
                .unwrap();
            if let Some(ticket) = waiting {
                break ticket.unsigned_abs();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        store(cp, ticket, "vmaf", 9000).await;
        cp.settle_quality_check(ticket).await;
    };

    let (first, ()) = tokio::join!(run_.execute(ComplianceExecutionOptions::default()), agent);

    let first = first.unwrap();
    assert_eq!(first.low_quality.len(), 1);
    let low = &first.low_quality[0];
    assert_eq!(low.missed, ["vmaf.average is 90, wanted at least 93"]);
    assert_eq!(low.job, Some(first.summary.job_id));
    assert_eq!(first.file_phases[0].outcome, "skipped");
    // The next run does not score it again, but still names it until somebody has decided.
    let second = run_.execute(ComplianceExecutionOptions::default()).await;
    assert_eq!(second.unwrap().low_quality, first.low_quality);
    let path = low.path.clone().unwrap();
    cp.accept_quality(&path, None).await.unwrap();
    let third = run_.execute(ComplianceExecutionOptions::default()).await;
    assert_eq!(third.unwrap().low_quality, []);
}
