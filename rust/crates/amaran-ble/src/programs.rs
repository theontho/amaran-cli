//! Host-driven timeline, audio and picker programs (ports of `programs.ts`
//! and the ffmpeg runtime of `media.ts`).
//!
//! A program snapshots its targets, reserves control (holding automatic CCT),
//! issues batched verified commands, and restores the snapshot afterwards
//! unless manual control took over.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, watch};

use amaran_mesh::media::{MediaSample, MediaSource, decode_audio, decode_image, media_command};
use amaran_mesh::programs::{Program, ProgramKind, Targets};
use amaran_mesh::util::js_round;
use amaran_mesh::{FixtureState, Mode};

use crate::clock::{Signal, iso_now, monotonic_ms, now_ms, sleep};
use crate::controller::{Args, BatchOptions, NO_EXPIRY, VerifiedController};
use crate::error::{BleError, Result};

/// Resolves program targets (`"all"`, keys and `group:` IDs) to fixture keys.
pub type TargetResolver = Arc<dyn Fn(&Targets) -> Result<Vec<String>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgramState {
    Preparing,
    Running,
    Restoring,
    Completed,
    Cancelled,
    Failed,
}

impl ProgramState {
    fn active(self) -> bool {
        matches!(self, Self::Preparing | Self::Running | Self::Restoring)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgramStatus {
    pub id: String,
    pub kind: ProgramKind,
    pub targets: Vec<String>,
    pub state: ProgramState,
    pub started_at: String,
    pub frames: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sample: Option<MediaSample>,
}

pub type MutationHook = Arc<dyn Fn() + Send + Sync>;

struct Job {
    status: Mutex<ProgramStatus>,
    program: Program,
    cancel: Signal,
    restore: AtomicBool,
    changed: AtomicBool,
    done: watch::Receiver<bool>,
    latest: Mutex<Option<MediaSample>>,
    wake: Notify,
    on_mutation: Option<MutationHook>,
}

impl Job {
    fn notify_mutation(&self) {
        if let Some(hook) = &self.on_mutation {
            hook();
        }
    }
    fn status(&self) -> ProgramStatus {
        self.status.lock().unwrap().clone()
    }
    fn set_state(&self, state: ProgramState) {
        self.status.lock().unwrap().state = state;
    }
    async fn finished(&self) {
        let mut done = self.done.clone();
        let _ = done.wait_for(|finished| *finished).await;
    }
}

#[derive(Default)]
struct Registry {
    jobs: IndexMap<String, Arc<Job>>,
    closed: bool,
    generations: HashMap<String, u64>,
}

pub struct Programs {
    controller: VerifiedController,
    targets: TargetResolver,
    registry: Mutex<Registry>,
    starts: tokio::sync::Mutex<()>,
    on_mutation: Option<MutationHook>,
}

const DURATION_END: &str = "Media duration completed";

impl Programs {
    pub fn new(controller: VerifiedController, targets: TargetResolver) -> Self {
        Self::with_mutation_hook(controller, targets, None)
    }

    pub fn with_mutation_hook(
        controller: VerifiedController,
        targets: TargetResolver,
        on_mutation: Option<MutationHook>,
    ) -> Self {
        Self {
            controller,
            targets,
            registry: Mutex::new(Registry::default()),
            starts: tokio::sync::Mutex::new(()),
            on_mutation,
        }
    }

    pub fn has_active_targets(&self, keys: &[String]) -> bool {
        if keys.is_empty() {
            return false;
        }
        let registry = self.registry.lock().unwrap();
        registry.jobs.values().any(|job| {
            let status = job.status();
            status.state.active() && status.targets.iter().any(|target| keys.contains(target))
        })
    }

    pub fn list(&self) -> Vec<ProgramStatus> {
        self.registry
            .lock()
            .unwrap()
            .jobs
            .values()
            .map(|job| job.status())
            .collect()
    }

    fn job(&self, id: &str) -> Result<Arc<Job>> {
        self.registry
            .lock()
            .unwrap()
            .jobs
            .get(id)
            .cloned()
            .ok_or_else(|| BleError::msg(format!("Unknown program {id}")))
    }

    pub fn get(&self, id: &str) -> Result<ProgramStatus> {
        Ok(self.job(id)?.status())
    }

    pub async fn wait(
        &self,
        id: &str,
        wait_ms: u64,
        cancel: Option<&Signal>,
        mut stop: Option<watch::Receiver<bool>>,
    ) -> Result<ProgramStatus> {
        let job = self.job(id)?;
        let wait_ms = wait_ms.min(60_000);
        if wait_ms == 0
            || !job.status().state.active()
            || cancel.is_some_and(Signal::is_aborted)
            || stop.as_ref().is_some_and(|rx| *rx.borrow())
        {
            return Ok(job.status());
        }
        let mut done = job.done.clone();
        let sleep = tokio::time::sleep(Duration::from_millis(wait_ms));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = done.wait_for(|finished| *finished) => break,
                () = async {
                    if let Some(signal) = cancel {
                        signal.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break,
                changed = async {
                    if let Some(rx) = stop.as_mut() {
                        rx.changed().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if changed.is_err() || stop.as_ref().is_some_and(|rx| *rx.borrow()) {
                        break;
                    }
                }
                () = &mut sleep => break,
            }
        }
        Ok(job.status())
    }

    pub async fn start(&self, value: &Value) -> Result<ProgramStatus> {
        if self.registry.lock().unwrap().closed {
            return Err(BleError::msg("Program manager is stopping"));
        }
        let program = Program::from_json(value)?;
        let keys = (self.targets)(&program.targets)?;
        if keys.is_empty() {
            return Err(BleError::msg("Program has no targets"));
        }
        let config = self.controller.config();
        let lights_by_key: HashMap<&str, &amaran_mesh::MeshLight> = config
            .lights
            .iter()
            .map(|light| (light.key.as_str(), light))
            .collect();
        let mut validated_models: Vec<amaran_mesh::LightModel> = Vec::with_capacity(4);
        for key in &keys {
            let light = lights_by_key
                .get(key.as_str())
                .copied()
                .ok_or_else(|| BleError::msg(format!("Unknown fixture {key}")))?;
            if validated_models.contains(&light.model) {
                continue;
            }
            program.validate_for_light(light)?;
            validated_models.push(light.model);
        }
        if let Some(source) = &program.source
            && !matches!(source, MediaSource::Samples { .. })
        {
            MediaProcess::check(source)?;
        }
        let generations: Vec<u64> = {
            let mut registry = self.registry.lock().unwrap();
            keys.iter()
                .map(|key| {
                    let value = registry.generations.get(key).copied().unwrap_or(0) + 1;
                    registry.generations.insert(key.clone(), value);
                    value
                })
                .collect()
        };
        let _turn = self.starts.lock().await;
        let superseded = || {
            let registry = self.registry.lock().unwrap();
            keys.iter()
                .zip(&generations)
                .any(|(key, generation)| registry.generations.get(key) != Some(generation))
        };
        if superseded() {
            return Err(BleError::msg("Program start superseded by newer control"));
        }
        self.cancel_existing(&keys).await;
        if superseded() {
            return Err(BleError::msg("Program start superseded by newer control"));
        }
        let mut registry = self.registry.lock().unwrap();
        if registry.closed {
            return Err(BleError::msg("Program manager is stopping"));
        }
        if registry
            .jobs
            .values()
            .filter(|job| job.status().state.active())
            .count()
            >= 4
        {
            return Err(BleError::msg("Too many active programs"));
        }
        let ids: Vec<String> = registry.jobs.keys().cloned().collect();
        for id in ids {
            if registry.jobs.len() >= 50 && !registry.jobs[&id].status().state.active() {
                registry.jobs.shift_remove(&id);
            }
        }
        let (done_tx, done_rx) = watch::channel(false);
        let job = Arc::new(Job {
            status: Mutex::new(ProgramStatus {
                id: uuid::Uuid::new_v4().to_string(),
                kind: program.kind,
                targets: keys,
                state: ProgramState::Preparing,
                started_at: iso_now(),
                frames: 0,
                error: None,
                last_sample: None,
            }),
            restore: AtomicBool::new(program.restore),
            program,
            cancel: Signal::new(),
            changed: AtomicBool::new(false),
            done: done_rx,
            latest: Mutex::new(None),
            wake: Notify::new(),
            on_mutation: self.on_mutation.clone(),
        });
        let status = job.status();
        registry.jobs.insert(status.id.clone(), job.clone());
        let controller = self.controller.clone();
        tokio::spawn(async move {
            run(&controller, &job).await;
            let _ = done_tx.send(true);
        });
        Ok(status)
    }

    /// Cancels programs touching `keys` without restoring (manual control took over).
    pub async fn cancel_targets(&self, keys: &[String]) {
        {
            let mut registry = self.registry.lock().unwrap();
            for key in keys {
                *registry.generations.entry(key.clone()).or_insert(0) += 1;
            }
        }
        self.cancel_existing(keys).await;
    }

    async fn cancel_existing(&self, keys: &[String]) {
        let jobs: Vec<Arc<Job>> = self
            .registry
            .lock()
            .unwrap()
            .jobs
            .values()
            .filter(|job| {
                let status = job.status();
                status.state.active() && status.targets.iter().any(|key| keys.contains(key))
            })
            .cloned()
            .collect();
        for job in &jobs {
            job.restore.store(false, Ordering::SeqCst);
            job.cancel
                .abort_with(BleError::msg("Manual control or another program took over"));
        }
        for job in jobs {
            job.finished().await;
        }
    }

    pub async fn stop(&self, id: &str) -> Result<ProgramStatus> {
        let job = self.job(id)?;
        job.cancel.abort_with(BleError::msg("Program stopped"));
        job.finished().await;
        Ok(job.status())
    }

    /// Accepts one client-pushed sample for a `samples` media program.
    pub fn sample(&self, id: &str, value: &Value) -> Result<()> {
        let job = self.registry.lock().unwrap().jobs.get(id).cloned();
        let accepting = job.as_ref().is_some_and(|job| {
            matches!(job.program.source, Some(MediaSource::Samples { .. }))
                && matches!(
                    job.status().state,
                    ProgramState::Preparing | ProgramState::Running
                )
                && !job.cancel.is_aborted()
        });
        let (Some(job), true) = (job, accepting) else {
            return Err(BleError::msg("Program is not accepting live samples"));
        };
        let sample = MediaSample::from_json(value)?;
        if sample.is_audio() != (job.program.kind == ProgramKind::Audio) {
            return Err(BleError::msg("Sample does not match the program kind"));
        }
        *job.latest.lock().unwrap() = Some(sample);
        job.wake.notify_one();
        Ok(())
    }

    /// Cancels every program without restoration and waits for them.
    pub async fn close(&self) {
        let jobs: Vec<Arc<Job>> = {
            let mut registry = self.registry.lock().unwrap();
            registry.closed = true;
            registry.jobs.values().cloned().collect()
        };
        for job in &jobs {
            job.restore.store(false, Ordering::SeqCst);
            job.cancel.abort_with(BleError::msg("Daemon stopped"));
        }
        for job in jobs {
            job.finished().await;
        }
    }
}

async fn command(
    controller: &VerifiedController,
    job: &Job,
    action: &str,
    args: Args,
    persist_steady: bool,
) -> Result<()> {
    job.cancel.check()?;
    job.changed.store(true, Ordering::SeqCst);
    job.notify_mutation();
    let targets = job.status().targets;
    let result = controller
        .batch_with_options(
            targets,
            action,
            args,
            Some(job.cancel.clone()),
            BatchOptions {
                persist_steady,
                ..BatchOptions::default()
            },
        )
        .await;
    job.notify_mutation();
    result?;
    job.status.lock().unwrap().frames += 1;
    Ok(())
}

fn args(value: Value) -> Args {
    match value {
        Value::Object(map) => map,
        _ => Args::new(),
    }
}

async fn run(controller: &VerifiedController, job: &Arc<Job>) {
    let program = &job.program;
    let cancel = &job.cancel;
    let targets = job.status().targets;
    let mut before: Option<IndexMap<String, FixtureState>> = None;
    let mut prior: IndexMap<String, i64> = IndexMap::new();
    let mut held = false;
    let result = async {
        let snapshot = controller
            .snapshot(Some(targets.clone()), true, None)
            .await?;
        before = Some(snapshot.clone());
        cancel.check()?;
        let now = now_ms();
        prior = controller
            .override_status(&targets)?
            .into_iter()
            .map(|(key, ms)| {
                let until = if ms >= NO_EXPIRY {
                    NO_EXPIRY
                } else if ms > 0 {
                    now + ms
                } else {
                    0
                };
                (key, until)
            })
            .collect();
        if program.kind != ProgramKind::Timeline
            && snapshot
                .values()
                .any(|state| state.sleep || state.mode == Mode::Effect)
        {
            return Err(BleError::msg(
                "Start media control with awake fixtures in steady CCT or HSI mode",
            ));
        }
        controller
            .reserve_control(
                targets.clone(),
                (program.duration / 60.0 + 1.0).max(30.0),
                Some(cancel.clone()),
            )
            .await?;
        held = true;
        job.set_state(ProgramState::Running);
        let started = monotonic_ms();
        if program.kind == ProgramKind::Timeline {
            for step in program.steps.as_deref().unwrap_or_default() {
                let wait = started as f64 + step.at * 1000.0 - monotonic_ms() as f64;
                sleep(wait.max(0.0) as u64, Some(cancel)).await?;
                command(
                    controller,
                    job,
                    step.action.as_str(),
                    step.args.clone(),
                    true,
                )
                .await?;
            }
            let wait = started as f64 + program.duration * 1000.0 - monotonic_ms() as f64;
            sleep(wait.max(0.0) as u64, Some(cancel)).await?;
        } else {
            run_media(controller, job).await?;
        }
        job.set_state(ProgramState::Completed);
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let mut status = job.status.lock().unwrap();
        status.state = if cancel.is_aborted() {
            ProgramState::Cancelled
        } else {
            ProgramState::Failed
        };
        status.error = Some(error.to_string());
    }
    if let (Some(before), true) = (before, job.restore.load(Ordering::SeqCst)) {
        let outcome = job.status().state;
        job.set_state(ProgramState::Restoring);
        let restored = async {
            if job.changed.load(Ordering::SeqCst) {
                job.notify_mutation();
                let result = controller.restore(before, None).await;
                job.notify_mutation();
                result?;
            }
            if held && !prior.is_empty() {
                let now = now_ms();
                let targets: IndexMap<String, Option<f64>> = prior
                    .iter()
                    .map(|(key, until)| {
                        let minutes = if *until >= NO_EXPIRY {
                            None
                        } else {
                            Some(((until - now) as f64 / 60_000.0).max(0.0))
                        };
                        (key.clone(), minutes)
                    })
                    .collect();
                controller.restore_overrides(targets, None).await?;
            }
            Ok::<(), BleError>(())
        }
        .await;
        let mut status = job.status.lock().unwrap();
        match restored {
            Ok(()) => {
                status.state = if cancel.is_aborted() && outcome != ProgramState::Failed {
                    ProgramState::Cancelled
                } else {
                    outcome
                };
            }
            Err(error) => {
                status.state = ProgramState::Failed;
                status.error = Some(match &status.error {
                    Some(previous) => format!("{previous}; Restoration failed: {error}"),
                    None => format!("Restoration failed: {error}"),
                });
            }
        }
    }
    let status = job.status();
    if status.state == ProgramState::Failed {
        eprintln!(
            "Program {} failed: {}",
            status.id,
            status.error.unwrap_or_default()
        );
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_media(controller: &VerifiedController, job: &Arc<Job>) -> Result<()> {
    let program = &job.program;
    let cancel = &job.cancel;
    let source = program
        .source
        .clone()
        .ok_or_else(|| BleError::msg("Missing media source"))?;
    let source_signal = cancel.child();
    let mut process = match source {
        MediaSource::Samples { .. } => None,
        source => Some(MediaProcess::spawn(&source)?),
    };
    let mut timer = {
        let signal = source_signal.clone();
        AbortOnDrop(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            signal.abort_with(BleError::msg(
                "Media capture did not start within 10 seconds",
            ));
        }))
    };
    let mut media_started: Option<i64> = None;
    let (mut smoothed, mut next) = (0.0f64, 0i64);
    let result = async {
        loop {
            let sample = match &mut process {
                Some(process) => match process.next(&source_signal).await? {
                    Some(sample) => sample,
                    None => break,
                },
                None => live_sample(job, &source_signal).await?,
            };
            cancel.check()?;
            let started = match media_started {
                Some(started) => started,
                None => {
                    let started = monotonic_ms();
                    media_started = Some(started);
                    let signal = source_signal.clone();
                    let duration = program.duration;
                    timer = AbortOnDrop(tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs_f64(duration)).await;
                        signal.abort_with(BleError::Aborted {
                            message: DURATION_END.into(),
                        });
                    }));
                    started
                }
            };
            if monotonic_ms() as f64 >= started as f64 + program.duration * 1000.0 {
                break;
            }
            sleep((next - monotonic_ms()).max(0) as u64, Some(cancel)).await?;
            job.status.lock().unwrap().last_sample = Some(sample);
            match sample {
                MediaSample::Audio { rms } => {
                    smoothed = 0.35 * (rms * program.gain).min(1.0) + 0.65 * smoothed;
                    let value = js_round(smoothed * program.max_brightness);
                    command(
                        controller,
                        job,
                        "brightness",
                        args(json!({ "value": value })),
                        false,
                    )
                    .await?;
                }
                MediaSample::Image { rgb } => {
                    let hex: String = rgb.iter().map(|value| format!("{value:02x}")).collect();
                    if hex == "000000" {
                        command(
                            controller,
                            job,
                            "brightness",
                            args(json!({ "value": 0 })),
                            false,
                        )
                        .await?;
                    } else {
                        let body = json!({ "color": format!("#{hex}"), "brightness": program.max_brightness });
                        command(controller, job, "color", args(body), false).await?;
                    }
                }
            }
            next = monotonic_ms() + 500;
        }
        Ok(())
    }
    .await;
    drop(timer);
    if let Some(process) = process {
        process.stop().await;
    }
    match result {
        Err(BleError::Aborted { message }) if message == DURATION_END && !cancel.is_aborted() => {}
        Err(error) => return Err(error),
        Ok(()) => cancel.check()?,
    }
    if job.status().frames == 0 {
        return Err(BleError::msg(
            "Media source produced no usable control frames",
        ));
    }
    Ok(())
}

async fn live_sample(job: &Job, signal: &Signal) -> Result<MediaSample> {
    loop {
        signal.check()?;
        if let Some(sample) = job.latest.lock().unwrap().take() {
            return Ok(sample);
        }
        tokio::select! {
            () = job.wake.notified() => {}
            () = signal.cancelled() => return Err(signal.reason()),
            () = tokio::time::sleep(Duration::from_secs(10)) => {
                return Err(BleError::msg("No live samples received for 10 seconds"));
            }
        }
    }
}

/// Locates ffmpeg (`AMARAN_FFMPEG_PATH`, then common locations and `PATH`).
pub fn media_executable() -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = match std::env::var_os("AMARAN_FFMPEG_PATH") {
        Some(configured) => vec![PathBuf::from(configured)],
        None => [
            "/opt/homebrew/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
            "/usr/bin/ffmpeg",
        ]
        .iter()
        .map(PathBuf::from)
        .chain(
            std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .filter(|directory| directory.is_absolute())
                .map(|directory| directory.join("ffmpeg")),
        )
        .collect(),
    };
    for candidate in candidates {
        if !candidate.exists() {
            continue;
        }
        let resolved = std::fs::canonicalize(&candidate)?;
        if !resolved.is_file() {
            return Err(BleError::msg("Configured ffmpeg executable is not a file"));
        }
        return Ok(resolved);
    }
    Err(BleError::msg(
        "ffmpeg was not found; install it or set AMARAN_FFMPEG_PATH to its executable",
    ))
}

#[derive(Default)]
struct ProcessState {
    latest: Option<MediaSample>,
    failure: Option<BleError>,
    ended: bool,
}

/// An ffmpeg capture reduced to the most recent sample. The daemon uses it
/// for media files; the CLI uses it for live camera and microphone capture.
pub struct MediaProcess {
    child: tokio::process::Child,
    state: Arc<Mutex<ProcessState>>,
    wake: Arc<Notify>,
    stderr: Arc<Mutex<String>>,
    stderr_reader: Option<tokio::task::JoinHandle<()>>,
}

impl MediaProcess {
    /// Checks that `source` can be captured here (arguments, crop and ffmpeg)
    /// without starting anything.
    pub fn check(source: &MediaSource) -> Result<()> {
        Self::command(source)?;
        media_executable()?;
        Ok(())
    }

    fn command(source: &MediaSource) -> Result<amaran_mesh::media::MediaCommand> {
        let file = match source {
            MediaSource::AudioFile { file } | MediaSource::ImageFile { file, .. } => {
                let resolved = std::fs::canonicalize(file)?;
                resolved.is_file().then_some(resolved)
            }
            _ => None,
        };
        Ok(media_command(
            source,
            file.as_deref(),
            cfg!(target_os = "macos"),
        )?)
    }

    pub fn spawn(source: &MediaSource) -> Result<Self> {
        let command = Self::command(source)?;
        let mut child = tokio::process::Command::new(media_executable()?)
            .args(&command.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let state = Arc::new(Mutex::new(ProcessState::default()));
        let wake = Arc::new(Notify::new());
        let stderr_text = Arc::new(Mutex::new(String::new()));
        let mut stderr_reader = None;
        if let Some(mut stderr) = child.stderr.take() {
            let text = stderr_text.clone();
            stderr_reader = Some(tokio::spawn(async move {
                let mut buffer = [0u8; 1024];
                while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
                    let mut text = text.lock().unwrap();
                    text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    if text.len() > 4096 {
                        let cut = text.len() - 4096;
                        let cut = (cut..text.len())
                            .find(|i| text.is_char_boundary(*i))
                            .unwrap_or(cut);
                        text.drain(..cut);
                    }
                }
            }));
        }
        if let Some(mut stdout) = child.stdout.take() {
            let (state, wake) = (state.clone(), wake.clone());
            let frame_bytes = command.frame_bytes;
            let audio = command.audio;
            tokio::spawn(async move {
                let mut pending = Vec::new();
                let mut buffer = vec![0u8; 16 * 1024];
                loop {
                    match stdout.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            pending.extend_from_slice(&buffer[..read]);
                            let mut st = state.lock().unwrap();
                            while pending.len() >= frame_bytes {
                                let frame: Vec<u8> = pending.drain(..frame_bytes).collect();
                                let decoded = if audio {
                                    decode_audio(&frame)
                                } else {
                                    decode_image(&frame)
                                };
                                match decoded {
                                    Ok(sample) => st.latest = Some(sample),
                                    Err(error) => st.failure = Some(error.into()),
                                }
                            }
                        }
                    }
                    wake.notify_one();
                }
                state.lock().unwrap().ended = true;
                wake.notify_one();
            });
        }
        Ok(Self {
            child,
            state,
            wake,
            stderr: stderr_text,
            stderr_reader,
        })
    }

    /// The most recent sample, or `None` once ffmpeg has ended cleanly.
    pub async fn next(&mut self, signal: &Signal) -> Result<Option<MediaSample>> {
        loop {
            signal.check()?;
            {
                let mut st = self.state.lock().unwrap();
                if let Some(failure) = st.failure.take() {
                    return Err(failure);
                }
                if let Some(sample) = st.latest.take() {
                    return Ok(Some(sample));
                }
                if st.ended {
                    break;
                }
            }
            tokio::select! {
                () = self.wake.notified() => {}
                () = signal.cancelled() => return Err(signal.reason()),
                () = tokio::time::sleep(Duration::from_secs(10)) => {
                    return Err(BleError::msg("No media frames received for 10 seconds"));
                }
            }
        }
        match self.child.wait().await {
            Ok(status) if !status.success() && !signal.is_aborted() => {
                // The process has exited, so its stderr pipe reaches EOF and the reader ends.
                if let Some(reader) = self.stderr_reader.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
                }
                let stderr = self.stderr.lock().unwrap().trim().to_string();
                Err(BleError::msg(if stderr.is_empty() {
                    format!(
                        "ffmpeg exited {}",
                        status
                            .code()
                            .map_or_else(|| "by signal".into(), |code| code.to_string())
                    )
                } else {
                    stderr
                }))
            }
            _ => Ok(None),
        }
    }

    pub async fn stop(mut self) {
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
    }
}
