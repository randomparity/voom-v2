#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "ffmpeg-worker advertises readiness with BOUND {...} on stdout, and \
              reports unproven probe codecs on stderr; it initializes no tracing \
              subscriber, so a log macro would be silently dropped"
)]
#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        reason = "tests use direct unwraps for assertion plumbing"
    )
)]

use voom_ffmpeg_worker::ffmpeg::ALL_AUDIO_ENCODERS;
use voom_ffmpeg_worker::{
    ALL_VIDEO_ENCODERS, AcceleratorBinding, DEFAULT_PROCESS_TIMEOUT, FfmpegConfig,
    VaapiDeviceBinding, operation_handler, preflight, preflight_from_process_env,
};
use voom_worker_protocol::{
    HttpServer, LocalWorkerBound, NvidiaVideoAcceleratorDescriptor, PARALLEL_JOBS_ENV,
    VaapiVideoAcceleratorDescriptor, VideoAcceleratorDescriptor,
    VideoToolboxVideoAcceleratorDescriptor, WorkerStartupError, load_worker_bind_addr_from_env,
    load_worker_credentials_from_env, serve_worker_http,
};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), WorkerStartupError> {
    let credentials = load_worker_credentials_from_env()?;
    let preflight = preflight_from_process_env().map_err(WorkerStartupError::dependency)?;
    report_unproven_capabilities(&preflight);
    let binding = bound_accelerator(&preflight)?;
    let accelerator = binding.as_ref().map(advertised_accelerator);
    let quality_metrics = preflight.quality_metrics.clone();
    let scorers = preflight.scorers.iter().map(|scorer| scorer.description());
    let scorers = scorers.collect();
    let config = ffmpeg_config_from_preflight(preflight, binding, parallel_jobs()?);
    let bind = load_worker_bind_addr_from_env()?;

    let server = HttpServer::new(credentials, operation_handler(config));
    let running = serve_worker_http(&server, bind).await?;

    let bound = LocalWorkerBound {
        addr: running.bound,
        accelerator,
        quality_metrics,
        scorers,
    };
    let bound = serde_json::to_string(&bound).map_err(WorkerStartupError::dependency)?;
    println!("BOUND {bound}");

    let shutdown_tx = running.shutdown;
    let joined = running.joined;
    let watchdog = std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0_u8; 1024];
        loop {
            match std::io::Read::read(&mut stdin, &mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = shutdown_tx.send(());
    });

    let _ = watchdog.join();
    let _ = joined.await;
    Ok(())
}

/// How many jobs share this machine. A worker started by hand has it for itself.
fn parallel_jobs() -> Result<usize, WorkerStartupError> {
    match std::env::var_os(PARALLEL_JOBS_ENV) {
        None => Ok(1),
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse().ok())
            .filter(|jobs| *jobs > 0)
            .ok_or_else(|| {
                WorkerStartupError::dependency(format!(
                    "{PARALLEL_JOBS_ENV} must be a whole number above 0"
                ))
            }),
    }
}

/// The share of one job. Reading the two videos limits a score, so more threads would not help.
fn scoring_threads(processors: usize, parallel_jobs: usize) -> usize {
    (processors / parallel_jobs).clamp(1, 16)
}

/// Names every codec whose hardware decode probe failed, and why.
///
/// A driver-build change moves capability with no VOOM configuration change, and
/// ADR 0052 §2's per-start probe is the only thing that detects it. When a decode
/// probe fails the worker still becomes ready — the codec simply stops being
/// advertised — so without this the operator sees candidates quietly disappear with
/// no statement of which codec stopped proving or why.
///
/// The reasons go to stderr, which the run-local supervisor already inherits,
/// rather than into the advertised descriptor: that descriptor is a durable
/// `deny_unknown_fields` payload, and an unproven codec is an operator diagnostic,
/// not a capability to persist.
fn report_unproven_capabilities(preflight: &preflight::FfmpegPreflight) {
    for line in unproven_decoder_lines(preflight)
        .into_iter()
        .chain(unproven_encode_lines(preflight))
    {
        eprintln!("{line}");
    }
}

/// One line per encode pixel format whose probe failed; the device stays usable for the formats
/// it did prove (ADR 0158, ADR 0165).
fn unproven_encode_lines(preflight: &preflight::FfmpegPreflight) -> Vec<String> {
    let nvidia = preflight.nvidia.iter().flat_map(|nvidia| {
        let device = format!("NVIDIA encode probe on UUID `{}`", nvidia.device_uuid);
        nvidia
            .encode_diagnostics
            .iter()
            .map(move |diagnostic| (device.clone(), diagnostic))
    });
    let vaapi = preflight.vaapi.iter().flat_map(|vaapi| {
        let device = format!("VAAPI encode probe on PCI address `{}`", vaapi.pci_address);
        vaapi
            .encode_diagnostics
            .iter()
            .map(move |diagnostic| (device.clone(), diagnostic))
    });
    nvidia
        .chain(vaapi)
        .map(|(probe, diagnostic)| {
            format!("{probe} did not prove {diagnostic}; that pixel format is not advertised")
        })
        .collect()
}

/// One line per unproven codec of the bound backend, each naming the backend, the
/// device identity that backend advertises, and the codec with its reason.
fn unproven_decoder_lines(preflight: &preflight::FfmpegPreflight) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(nvidia) = preflight.nvidia.as_ref() {
        let device = format!("UUID `{}`", nvidia.device_uuid);
        push_unproven_lines(&mut lines, "NVIDIA", &device, &nvidia.decoder_diagnostics);
    }
    if let Some(vaapi) = preflight.vaapi.as_ref() {
        let device = format!("PCI address `{}`", vaapi.pci_address);
        push_unproven_lines(&mut lines, "VAAPI", &device, &vaapi.decoder_diagnostics);
    }
    if let Some(videotoolbox) = preflight.videotoolbox.as_ref() {
        let device = format!("resource `{}`", videotoolbox.resource_id);
        push_unproven_lines(
            &mut lines,
            "VideoToolbox",
            &device,
            &videotoolbox.decoder_diagnostics,
        );
    }
    lines
}

fn push_unproven_lines(
    lines: &mut Vec<String>,
    backend: &str,
    device: &str,
    diagnostics: &[String],
) {
    lines.extend(diagnostics.iter().map(|diagnostic| {
        format!(
            "{backend} decode probe on {device} did not prove {diagnostic}; \
             that codec is not advertised"
        )
    }));
}

fn videotoolbox_descriptor(
    videotoolbox: preflight::VideoToolboxPreflight,
) -> VideoToolboxVideoAcceleratorDescriptor {
    VideoToolboxVideoAcceleratorDescriptor {
        hardware_token: format!("videotoolbox:{}", videotoolbox.resource_id),
        resource_id: videotoolbox.resource_id,
        model_identifier: videotoolbox.model_identifier,
        chip_name: videotoolbox.chip_name,
        macos_version: videotoolbox.macos_version,
        macos_build: videotoolbox.macos_build,
        encoders: videotoolbox.encoders,
        decoders: videotoolbox.decoders,
        max_sessions: videotoolbox.max_sessions,
    }
}

fn nvidia_descriptor(nvidia: preflight::NvidiaPreflight) -> NvidiaVideoAcceleratorDescriptor {
    NvidiaVideoAcceleratorDescriptor {
        hardware_token: format!("nvidia:{}", nvidia.device_uuid),
        device_uuid: nvidia.device_uuid,
        device_name: nvidia.device_name,
        driver_version: nvidia.driver_version,
        encoders: vec!["hevc_nvenc".to_owned()],
        decoders: nvidia.decoders,
        max_sessions: nvidia.max_sessions,
        encode_pixel_formats: nvidia.encode_pixel_formats,
    }
}

/// The one device this worker bound, if any.
///
/// One worker binds one accelerator, so both backends being configured is a
/// configuration error rather than something to silently pick between. Preflight
/// already refuses it; deciding it once here means neither the advertised
/// descriptor nor the command builder can later disagree about which device is
/// bound.
fn bound_accelerator(
    preflight: &preflight::FfmpegPreflight,
) -> Result<Option<AcceleratorBinding>, WorkerStartupError> {
    match (&preflight.nvidia, &preflight.vaapi, &preflight.videotoolbox) {
        (None, None, None) => Ok(None),
        (Some(nvidia), None, None) => Ok(Some(AcceleratorBinding::Nvidia(nvidia_descriptor(
            nvidia.clone(),
        )))),
        (None, Some(vaapi), None) => Ok(Some(AcceleratorBinding::Vaapi(vaapi_device_binding(
            vaapi.clone(),
        )))),
        (None, None, Some(videotoolbox)) => Ok(Some(AcceleratorBinding::VideoToolbox(
            videotoolbox_descriptor(videotoolbox.clone()),
        ))),
        _ => Err(WorkerStartupError::dependency(
            "worker bound more than one accelerator; run one worker per device".to_owned(),
        )),
    }
}

/// Tags the bound device for the `BOUND` readiness line. The render node stays out
/// of the advertised payload: the control plane schedules on the PCI address, and a
/// node path is a local detail of the worker that resolved it.
fn advertised_accelerator(binding: &AcceleratorBinding) -> VideoAcceleratorDescriptor {
    match binding {
        AcceleratorBinding::Nvidia(nvidia) => VideoAcceleratorDescriptor::Nvidia(nvidia.clone()),
        AcceleratorBinding::Vaapi(vaapi) => {
            VideoAcceleratorDescriptor::Vaapi(vaapi.descriptor.clone())
        }
        AcceleratorBinding::VideoToolbox(videotoolbox) => {
            VideoAcceleratorDescriptor::VideoToolbox(videotoolbox.clone())
        }
    }
}

/// Pairs the probe-proven capability with the render node the probes ran on, so
/// command generation can name that node for `-vaapi_device` / `-hwaccel_device`
/// without re-resolving the PCI address.
fn vaapi_device_binding(vaapi: preflight::VaapiPreflight) -> VaapiDeviceBinding {
    VaapiDeviceBinding {
        render_node: vaapi.render_node.clone(),
        descriptor: vaapi_accelerator_descriptor(vaapi),
    }
}

/// The VAAPI capability the worker advertises.
///
/// Every field comes from a probe that ran on the bound node (ADR 0052 §2), so
/// `encoders` and `decoders` are what this driver build actually did, not what
/// `FFmpeg` or `vainfo` listed. There is no `hardware_token` field: the token is
/// derived from the PCI address at the binding site.
fn vaapi_accelerator_descriptor(
    vaapi: preflight::VaapiPreflight,
) -> VaapiVideoAcceleratorDescriptor {
    VaapiVideoAcceleratorDescriptor {
        pci_address: vaapi.pci_address,
        device_name: vaapi.device_name,
        driver_version: vaapi.driver_version,
        encoders: vaapi.encoders,
        decoders: vaapi.decoders,
        max_sessions: vaapi.max_sessions,
        encode_pixel_formats: vaapi.encode_pixel_formats,
    }
}

fn ffmpeg_config_from_preflight(
    preflight: preflight::FfmpegPreflight,
    binding: Option<AcceleratorBinding>,
    parallel_jobs: usize,
) -> FfmpegConfig {
    let available_video_encoders: Vec<String> = ALL_VIDEO_ENCODERS
        .iter()
        .filter(|encoder| preflight.has_encoder(encoder))
        .map(|encoder| (*encoder).to_owned())
        .collect();
    let available_audio_encoders: Vec<String> = ALL_AUDIO_ENCODERS
        .iter()
        .filter(|encoder| preflight.has_encoder(encoder))
        .map(|encoder| (*encoder).to_owned())
        .collect();
    let config = FfmpegConfig::new(
        preflight.ffmpeg_path,
        preflight.ffprobe_path,
        preflight.ffmpeg_version,
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_ffprobe_version(preflight.ffprobe_version)
    .with_available_video_encoders(available_video_encoders)
    .with_available_audio_encoders(available_audio_encoders)
    .with_pcm_wavex(preflight.pcm_wavex)
    .with_audio_duration(preflight.audio_duration)
    .with_deinterlace_filter(preflight.deinterlace_filter)
    .with_missing_film_filters(preflight.missing_film_filters)
    .with_quality_metrics(preflight.quality_metrics)
    .with_scorers(preflight.scorers)
    .with_scoring_threads(scoring_threads(
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        parallel_jobs,
    ));
    match binding {
        Some(AcceleratorBinding::Nvidia(nvidia)) => config.with_accelerator(nvidia),
        Some(AcceleratorBinding::Vaapi(vaapi)) => config.with_vaapi_device(vaapi),
        Some(AcceleratorBinding::VideoToolbox(videotoolbox)) => {
            config.with_videotoolbox_device(videotoolbox)
        }
        None => config,
    }
}

#[cfg(test)]
#[path = "main_test.rs"]
mod tests;
