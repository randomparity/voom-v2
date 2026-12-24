//! Finds the encoder setting for a quality target, encodes with it and checks the result (ADR 0176).

mod score;
mod search;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use tokio::task::JoinSet;
use voom_core::{QualityTarget, encoder_descriptor};
use voom_worker_protocol::{
    OriginalKeptReason, QUALITY_FOLDER_PREFIX, QualityEncode, QualityReport, QualitySamples,
    QualityTry, ToolRunPurpose, TranscodeVideoRequest,
};

use super::args::cpu_filters;
use super::options;
use super::probe::other_bytes;
use super::video::{check_options, codec_args, run_ffmpeg_transcode, sample_command};
use super::{FfmpegConfig, FfmpegError, InputProbe, OutputProbe, VideoTranscodeInput};
use score::Scoring;
pub(crate) use score::quality_test_graphs;
use search::{Encoded, Plan, Step, Verdict};

const SAMPLES: u64 = 20;
const SAMPLE_MS: u64 = 4000;
/// The scores of so many samples are calculated at the same time.
const PARALLEL_SCORES: usize = 4;

/// How a video step with a quality target ended.
pub(crate) struct QualityOutcome {
    /// The new file, or why the original stays.
    pub(crate) result: Result<OutputProbe, OriginalKeptReason>,
    pub(crate) report: QualityReport,
}

/// Converts the video of `request` with the setting that its target needs, or decides to keep the
/// original.
///
/// # Errors
/// Fails like any `FFmpeg` run, and when a score cannot be calculated.
pub(crate) async fn convert_to_target(
    config: &FfmpegConfig,
    request: &TranscodeVideoRequest,
    target: QualityTarget,
    input: &InputProbe,
    source_bytes: u64,
) -> Result<QualityOutcome, FfmpegError> {
    let mut job = Job::prepare(config, request, target, input, source_bytes).await?;
    let mut setting = loop {
        match job.plan.next(&job.report.tries) {
            Step::Try(setting) => {
                let result = job.try_setting(setting).await?;
                job.report.tries.push(result);
            }
            Step::Encode(setting) => break setting,
            Step::Keep(reason) => return Ok(job.end(Err(reason))),
        }
    };
    loop {
        let (path, probe, verdict) = job.encode(setting).await?;
        match verdict {
            Verdict::Accept => {
                publish(&path, Path::new(&request.output.path)).await?;
                return Ok(job.end(Ok(probe)));
            }
            Verdict::Again(next) => {
                tokio::fs::remove_file(&path).await.map_err(file_error)?;
                setting = next;
            }
            Verdict::Keep(reason) => return Ok(job.end(Err(reason))),
        }
    }
}

struct Job<'a> {
    config: &'a FfmpegConfig,
    request: &'a TranscodeVideoRequest,
    input: VideoTranscodeInput<'a>,
    plan: Plan,
    scoring: Scoring,
    /// Removed with everything in it when the job ends.
    folder: tempfile::TempDir,
    source_path: PathBuf,
    /// The size of the source's other tracks.
    other_bytes: u64,
    duration_ms: u64,
    report: QualityReport,
}

impl<'a> Job<'a> {
    async fn prepare(
        config: &'a FfmpegConfig,
        request: &'a TranscodeVideoRequest,
        target: QualityTarget,
        input: &'a InputProbe,
        source_bytes: u64,
    ) -> Result<Self, FfmpegError> {
        let profile = &request.profile;
        let (descriptor, plan) = encoder_descriptor(&profile.encoder)
            .and_then(|descriptor| {
                let plan = Plan::new(profile, target, descriptor, source_bytes)?;
                Some((descriptor, plan))
            })
            .ok_or_else(|| {
                FfmpegError::RequestRejected(format!(
                    "encoder `{}` cannot follow a quality target",
                    profile.encoder
                ))
            })?;
        let duration_ms = input.duration_ms.ok_or_else(|| {
            FfmpegError::UnsupportedInput(
                "the source does not state how long it is, so a quality target cannot be checked"
                    .to_owned(),
            )
        })?;
        let source_path = std::path::absolute(&request.input.path).map_err(file_error)?;
        config.progress.set("measuring the source video".to_owned());
        let other_bytes = other_bytes(config, &source_path, input, source_bytes).await?;
        let (width, height) = output_size(
            (input.width, input.height),
            profile.max_width,
            profile.max_height,
        );
        let pixel_format = voom_core::expected_output_pixel_format(profile)
            .map_err(FfmpegError::OutputFactsMismatch)?
            .unwrap_or(&input.pixel_format)
            .to_owned();
        let scoring = Scoring {
            metric: target.metric,
            source_filters: cpu_filters(
                profile,
                input.width,
                input.height,
                input.unmarked_field_order,
            ),
            pixel_format,
            threads: config.scoring_threads,
            model: score::vmaf_model(width, height),
        };
        let report = QualityReport {
            setting_name: descriptor.quality_domain.setting_name().to_owned(),
            model: scoring.model_name(),
            samples: samples(duration_ms),
            tries: Vec::new(),
            encodes: Vec::new(),
        };
        Ok(Self {
            config,
            request,
            input: input.into(),
            plan,
            scoring,
            folder: private_folder(Path::new(&request.output.staging_root))?,
            source_path,
            other_bytes,
            duration_ms,
            report,
        })
    }

    fn end(self, result: Result<OutputProbe, OriginalKeptReason>) -> QualityOutcome {
        QualityOutcome {
            result,
            report: self.report,
        }
    }

    /// The arguments that select each sample; one empty entry stands for the whole video.
    fn sample_args(&self) -> Vec<Vec<OsString>> {
        let Some(samples) = &self.report.samples else {
            return vec![Vec::new()];
        };
        let seconds = |ms: u64| OsString::from(format!("{}.{:03}", ms / 1000, ms % 1000));
        samples
            .positions_ms
            .iter()
            .map(|position| {
                vec![
                    "-ss".into(),
                    seconds(*position),
                    "-t".into(),
                    seconds(samples.length_ms),
                ]
            })
            .collect()
    }

    /// Encodes the samples one after the other, because a GPU counts each encode as a session, and
    /// scores them meanwhile.
    async fn try_setting(&self, setting: u8) -> Result<QualityTry, FfmpegError> {
        self.config.progress.set(format!(
            "finding the setting: try {} with {} {setting}",
            self.report.tries.len() + 1,
            self.report.setting_name
        ));
        let request = TranscodeVideoRequest {
            profile: self.request.profile.with_fixed_quality(setting),
            ..self.request.clone()
        };
        let codec_args = codec_args(&request.profile, self.input, false)?;
        check_options(self.config, &request, self.input, &codec_args).await?;

        let parallel = self.scoring.threads.clamp(1, PARALLEL_SCORES);
        let scoring = Scoring {
            threads: self.scoring.threads / parallel,
            ..self.scoring.clone()
        };
        let quiet = FfmpegConfig {
            tool_runs: self.config.tool_runs.only_failures(),
            ..self.config.clone()
        };
        let mut encoded_bytes = 0;
        let mut running = JoinSet::new();
        let mut scored: Vec<(usize, Vec<f64>)> = Vec::new();
        for (index, sample) in self.sample_args().into_iter().enumerate() {
            // The other samples differ from the first one only in their position.
            let config = if index == 0 { self.config } else { &quiet };
            let path = self
                .folder
                .path()
                .join(format!("try-{setting}-{index}.mkv"));
            let command = sample_command(config, &request, self.input, &sample, &path)?;
            options::encode(config, command, &request.profile, ToolRunPurpose::Sample).await?;
            encoded_bytes += file_size(&path).await?;
            while running.len() >= parallel {
                scored.extend(finished(running.join_next().await)?);
            }
            let (config, scoring) = (config.clone(), scoring.clone());
            let source = self.source_path.clone();
            running.spawn(async move {
                let scores = scoring.run(&config, &path, &source, &sample).await?;
                tokio::fs::remove_file(&path).await.map_err(file_error)?;
                Ok((index, scores))
            });
        }
        while !running.is_empty() {
            scored.extend(finished(running.join_next().await)?);
        }
        // The same order gives the same rounding.
        scored.sort_by_key(|(index, _)| *index);
        let scores: Vec<f64> = scored.into_iter().flat_map(|(_, scores)| scores).collect();
        Ok(QualityTry {
            setting,
            average: score::average(&scores),
            estimated_bytes: self
                .other_bytes
                .saturating_add(self.whole_video(encoded_bytes)),
        })
    }

    /// The size of the whole video, from the size of its samples.
    fn whole_video(&self, sample_bytes: u64) -> u64 {
        let Some(samples) = &self.report.samples else {
            return sample_bytes;
        };
        let sampled_ms = u128::from(samples.length_ms) * samples.positions_ms.len() as u128;
        let bytes = u128::from(sample_bytes) * u128::from(self.duration_ms) / sampled_ms.max(1);
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }

    async fn encode(
        &mut self,
        setting: u8,
    ) -> Result<(PathBuf, OutputProbe, Verdict), FfmpegError> {
        self.config.progress.set(format!(
            "encoding the whole file with {} {setting}",
            self.report.setting_name
        ));
        // Each encode has its own name, so that the record of a discarded one cannot stand for
        // the published one.
        let name = format!(
            "encode-{}.{}",
            self.report.encodes.len() + 1,
            self.request.output.container
        );
        let path = self.folder.path().join(&name);
        let mut request = self.request.clone();
        request.profile = self.request.profile.with_fixed_quality(setting);
        path.to_str()
            .ok_or_else(|| file_error("the staging folder is not valid UTF-8"))?
            .clone_into(&mut request.output.path);
        let probe = run_ffmpeg_transcode(self.config, &request, self.input).await?;

        let encoded = Encoded {
            setting,
            size_bytes: file_size(&path).await?,
            is_second: !self.report.encodes.is_empty(),
        };
        let mut verdict = self.plan.judge_size(&self.report.tries, encoded);
        let mut scores = None;
        if verdict == Verdict::Accept {
            self.config
                .progress
                .set("checking the whole file".to_owned());
            let config = FfmpegConfig {
                process_timeout: score::time_limit(self.config, self.duration_ms),
                ..self.config.clone()
            };
            let frames = self
                .scoring
                .run(&config, &path, &self.source_path, &[])
                .await?;
            let measured = score::summary(&frames, self.duration_ms);
            verdict = self
                .plan
                .judge_scores(&self.report.tries, encoded, measured);
            scores = Some(measured);
        }
        let folder = self.folder.path().file_name().unwrap_or_default();
        self.report.encodes.push(QualityEncode {
            setting,
            written_as: format!("{}/{name}", folder.to_string_lossy()),
            size_bytes: encoded.size_bytes,
            scores,
        });
        Ok((path, probe, verdict))
    }
}

/// The size of the picture after the scaling of the job, which keeps its shape.
fn output_size(
    (width, height): (u32, u32),
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> (u32, u32) {
    let capped_width = width.min(max_width.unwrap_or(u32::MAX));
    let capped_height = height.min(max_height.unwrap_or(u32::MAX));
    if (capped_width, capped_height) == (width, height) {
        return (width, height);
    }
    // The scale filter rounds to the nearest pixel, and then down to an even number.
    let scaled = |side: u32, by: u32, of: u32| {
        let of = u64::from(of.max(1));
        let rounded = (u64::from(side) * u64::from(by) + of / 2) / of;
        u32::try_from(rounded).unwrap_or(u32::MAX)
    };
    (
        capped_width.min(scaled(width, capped_height, height)) / 2 * 2,
        capped_height.min(scaled(height, capped_width, width)) / 2 * 2,
    )
}

/// Evenly spread samples, unless they would cover half of the video.
fn samples(duration_ms: u64) -> Option<QualitySamples> {
    (duration_ms >= 2 * SAMPLES * SAMPLE_MS).then(|| QualitySamples {
        length_ms: SAMPLE_MS,
        positions_ms: (0..SAMPLES)
            .map(|index| (2 * index + 1) * duration_ms / (2 * SAMPLES) - SAMPLE_MS / 2)
            .collect(),
    })
}

type Scored = Result<(usize, Vec<f64>), FfmpegError>;

fn finished(
    joined: Option<Result<Scored, tokio::task::JoinError>>,
) -> Result<Option<(usize, Vec<f64>)>, FfmpegError> {
    joined
        .transpose()
        .map_err(|err| FfmpegError::FfmpegFailed(format!("scoring a sample stopped: {err}")))?
        .transpose()
}

fn private_folder(staging: &Path) -> Result<tempfile::TempDir, FfmpegError> {
    let staging = std::path::absolute(staging).map_err(file_error)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(QUALITY_FOLDER_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(staging).map_err(file_error)
}

async fn file_size(path: &Path) -> Result<u64, FfmpegError> {
    Ok(tokio::fs::metadata(path).await.map_err(file_error)?.len())
}

async fn publish(encoded: &Path, planned: &Path) -> Result<(), FfmpegError> {
    if tokio::fs::try_exists(planned).await.map_err(file_error)? {
        return Err(file_error("the planned output file already exists"));
    }
    tokio::fs::rename(encoded, planned)
        .await
        .map_err(file_error)
}

fn file_error(error: impl std::fmt::Display) -> FfmpegError {
    FfmpegError::FfmpegFailed(format!("working files of the quality target: {error}"))
}

#[cfg(test)]
#[path = "quality_test.rs"]
mod tests;
