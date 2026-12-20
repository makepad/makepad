//! Wallpapers made by the AI Hub: the prompt and size asked for, one worker
//! thread that runs the job and keeps the gallery, the schedule, and the
//! state the settings window is told.
//!
//! A job goes only where its model is installed already, so a wallpaper never
//! starts a download. Other machines on the network are asked only where the
//! settings allow LAN models. With no model to be had the wallpaper in use
//! stays as it is and the status says why.

pub use makepad_app_settings::wire;

use makepad_ai_hub::client::ArtifactBytes;
use makepad_ai_hub::fleet::{self, BoxSnapshot};
use makepad_ai_hub::job::*;
use makepad_ai_hub::protocol::GenerateRequestJson;
use makepad_ai_hub::registry::Domain;
use makepad_widgets::makepad_micro_serde::*;
use makepad_widgets::makepad_platform::thread::{SignalToUI, TaskHandle, ThreadOptions};
use makepad_widgets::*;
use makepad_wm_api::os_settings::*;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::time::Duration;
use wire::{AiState, AiStatus, GalleryItem};

const UPSCALER: &str = "realesrgan-x4plus";
/// A display wider than this is worth an upscale.
const UPSCALE_ABOVE: f64 = 2048.0;
const POLL: Duration = Duration::from_millis(500);
/// A scheduled run put off (battery, fullscreen) is tried again after this.
const DEFER_SECS: u64 = 600;
/// How long the schedule stays quiet after a person cancels a run.
const CANCEL_SECS: u64 = 3600;

/// Where the person's pictures are kept; `None` without a file system.
pub fn pictures_dir() -> Option<PathBuf> {
    if cfg!(target_arch = "wasm32") {
        return None;
    }
    if cfg!(makepad_os) {
        return Some(PathBuf::from("/home").join("Pictures/Wallpapers"));
    }
    Some(crate::theme::makepad_home().join("wallpapers"))
}

fn gallery_dir(pictures: &Path) -> PathBuf {
    pictures.join("AI")
}

/// The render size for a display of `width` × `height`: the listed shape
/// nearest its own, each side a multiple of 64.
pub fn resolution(width: f64, height: f64) -> (u32, u32) {
    const SIZES: [(u32, u32); 7] =
        [(1344, 768), (1216, 768), (1536, 640), (1280, 832), (1152, 896), (768, 1344), (896, 1152)];
    if !(width > 0.0 && height > 0.0) {
        return SIZES[0];
    }
    let shape = (width / height).ln();
    let off = |(w, h): &(u32, u32)| ((*w as f64 / *h as f64).ln() - shape).abs();
    *SIZES.iter().min_by(|a, b| off(a).total_cmp(&off(b))).unwrap_or(&SIZES[0])
}

/// The prompt as sent: the person's words, the style, and light to match.
pub fn expand_prompt(ai: &AiWallpaperSettings, dark: bool, hour: Option<u32>) -> String {
    use AiWallpaperStyle as S;
    let style = match ai.style_preset {
        S::MinimalistGlass => "minimalist frosted glass shapes, soft gradients, generous negative space",
        S::AlpineLandscape => "sweeping alpine landscape, layered mountains, atmospheric depth",
        S::AbstractFluid => "abstract flowing liquid forms, smooth colour transitions",
        S::JapaneseArchitecture => "serene Japanese architecture, clean lines, natural materials",
        S::SpaceNebula => "deep space nebula, fine star field, luminous gas clouds",
        S::IsometricStudio => "isometric studio scene, tidy miniature detail, soft shadows",
        S::Custom => "",
    };
    let light = match (ai.match_appearance, dark) {
        (false, _) => "",
        (true, true) => "dark low-key evening light, deep muted tones",
        (true, false) => "bright airy daylight, light tones",
    };
    let time = match hour {
        Some(5..=10) => "morning light",
        Some(11..=16) => "midday light",
        Some(17..=20) => "golden hour light",
        Some(_) => "night light",
        None => "",
    };
    [ai.prompt.trim(), style, light, time, "desktop wallpaper, no text, no watermark"]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// When the schedule next runs, in Unix seconds. `after` is now, or just past
/// the last try; `offset` is local time's distance from UTC; `boot` is when
/// the desktop started, `None` once its boot run is done.
pub fn next_fire(schedule: AiWallpaperSchedule, after: u64, last: u64, offset: i64, boot: Option<u64>) -> Option<u64> {
    let since_last = |every: u64| if last == 0 { after } else { (last + every).max(after) };
    match schedule {
        AiWallpaperSchedule::Off => None,
        AiWallpaperSchedule::OnBoot => boot.map(|boot| boot + 15),
        AiWallpaperSchedule::Hourly => Some(since_last(3600)),
        AiWallpaperSchedule::Daily => Some(since_last(86_400)),
        AiWallpaperSchedule::TimeOfDay { hour, minute } => {
            let wanted = hour.min(23) as i64 * 3600 + minute.min(59) as i64 * 60;
            let local = after as i64 + offset;
            let wait = (wanted - local.rem_euclid(86_400)).rem_euclid(86_400);
            Some(after + wait as u64)
        }
    }
}

/// A scheduled run waits on a low battery and while something is fullscreen.
pub fn should_defer(battery: Option<(u8, bool)>, fullscreen: bool) -> bool {
    fullscreen || battery.is_some_and(|(percent, charging)| percent < 25 && !charging)
}

/// How long after the `failures`th scheduled failure in a row to try again.
pub fn retry_delay(failures: u32) -> u64 {
    (300u64 << failures.saturating_sub(1).min(8)).min(6 * 3600)
}

fn local_offset(now: u64) -> i64 {
    let Some(local) = makepad_civil_time::local(now as i64) else { return 0 };
    let of_day = local.hour as i64 * 3600 + local.minute as i64 * 60 + local.second as i64;
    let mut offset = (of_day - now as i64).rem_euclid(86_400);
    if offset > 14 * 3600 {
        offset -= 86_400;
    }
    offset
}

// The gallery: a picture and a sidecar of the same name.

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct Meta {
    pub prompt: String,
    pub style_preset: AiWallpaperStyle,
    pub model: String,
    pub seed: u64,
    pub width: u32,
    pub height: u32,
    pub created_unix: u64,
    pub favorite: bool,
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut part = path.as_os_str().to_os_string();
    part.push(".tmp");
    std::fs::write(&part, bytes)
        .and_then(|()| std::fs::rename(&part, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })
}

fn read_meta(sidecar: &Path) -> Option<Meta> {
    Meta::deserialize_json(&std::fs::read_to_string(sidecar).ok()?).ok()
}

/// Keeps a picture and its sidecar under a name not taken.
pub fn store(dir: &Path, bytes: &[u8], extension: &str, meta: &Meta) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let slug: String = meta
        .prompt
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .take(40)
        .collect();
    let stem = format!("{}-{}", meta.created_unix, if slug.is_empty() { "wallpaper" } else { &slug });
    let mut name = stem.clone();
    let mut n = 2;
    while dir.join(format!("{name}.json")).exists() {
        name = format!("{stem}-{n}");
        n += 1;
    }
    let picture = dir.join(format!("{name}.{extension}"));
    write_atomic(&picture, bytes)?;
    write_atomic(&dir.join(format!("{name}.json")), meta.serialize_json().as_bytes())?;
    Ok(picture)
}

/// The gallery, newest first.
pub fn load_gallery(dir: &Path) -> Vec<GalleryItem> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut items: Vec<GalleryItem> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|sidecar| {
            let meta = read_meta(&sidecar)?;
            let picture = ["png", "jpg"].iter().map(|e| sidecar.with_extension(e)).find(|p| p.is_file())?;
            Some(GalleryItem {
                path: picture.to_string_lossy().into_owned(),
                prompt: meta.prompt,
                model: meta.model,
                created_unix: meta.created_unix,
                favorite: meta.favorite,
            })
        })
        .collect();
    items.sort_by(|a, b| (b.created_unix, &b.path).cmp(&(a.created_unix, &a.path)));
    items
}

/// The sidecar of `picture`, only for a picture this gallery made: a path
/// from a client never reaches another file.
fn owned(dir: &Path, picture: &str) -> Option<PathBuf> {
    let picture = Path::new(picture);
    if picture.parent() != Some(dir) {
        return None;
    }
    let sidecar = picture.with_extension("json");
    read_meta(&sidecar).map(|_| sidecar)
}

pub fn set_favorite(dir: &Path, picture: &str, on: bool) -> bool {
    let Some(sidecar) = owned(dir, picture) else { return false };
    let Some(mut meta) = read_meta(&sidecar) else { return false };
    meta.favorite = on;
    write_atomic(&sidecar, meta.serialize_json().as_bytes()).is_ok()
}

pub fn delete(dir: &Path, picture: &str) -> bool {
    let Some(sidecar) = owned(dir, picture) else { return false };
    let removed = std::fs::remove_file(picture).is_ok();
    let _ = std::fs::remove_file(sidecar);
    removed
}

/// Removes the oldest pictures beyond `keep_newest`. Favourites and `in_use`
/// are never removed and do not count.
pub fn prune(dir: &Path, keep_newest: u32, in_use: &str) {
    for item in load_gallery(dir)
        .into_iter()
        .filter(|item| !item.favorite && item.path != in_use)
        .skip(keep_newest as usize)
    {
        delete(dir, &item.path);
    }
}

// Where a job runs.

/// The local hub when there is one, else the LAN nodes that have the model.
pub struct WallpaperRouter {
    pub local: Option<String>,
}

impl GenRouter for WallpaperRouter {
    fn route(&self, domain: &str, request: &GenerateRequestJson, excluded: &[String]) -> Result<GenPick, String> {
        match &self.local {
            Some(url) => FixedRouter(url.clone()).route(domain, request, excluded),
            None => FleetRouter { installed_only: true }.route(domain, request, excluded),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Submit to this hub; `None` routes over the LAN.
    pub local: Option<String>,
    /// Ask the local hub to pass the job on to the fleet.
    pub through_fleet: bool,
    pub model: String,
}

/// Picks where `wanted` (empty: any) of `domain` runs. `lan` is empty where
/// LAN models are off.
pub fn choose(local: Option<&BoxSnapshot>, lan: &[BoxSnapshot], domain: &str, wanted: &str) -> Result<Plan, String> {
    let all: Vec<BoxSnapshot> = local.into_iter().chain(lan).cloned().collect();
    let Some((model, _)) = fleet::installed_model(&all, domain, wanted) else {
        return Err(if all.is_empty() {
            "no AI Hub is running. Start AI Hub, then generate again.".to_string()
        } else if wanted.is_empty() {
            format!("no AI Hub has an {domain} model installed. Install one in AI Hub.")
        } else {
            format!("{wanted} is not installed on any AI Hub that answers.")
        });
    };
    let local = local.map(|snapshot| snapshot.base_url.clone());
    Ok(Plan { through_fleet: local.is_some() && !lan.is_empty(), local, model })
}

struct Hubs {
    local: Option<BoxSnapshot>,
    lan: Vec<BoxSnapshot>,
}

fn hubs(lan_allowed: bool) -> Hubs {
    let local = makepad_ai_hub::machine::read_node_entries()
        .into_iter()
        .filter(|(_, entry)| entry.port != 0)
        .filter_map(|(_, entry)| probe_node(&format!("http://127.0.0.1:{}", entry.port)).ok())
        .find(|snapshot| snapshot.health.as_ref().is_some_and(|h| h.service == makepad_ai_hub::SERVICE_NAME));
    let lan = if lan_allowed {
        let listener = makepad_ai_hub::discovery::start_listener();
        if listener.nodes().is_empty() {
            // the first beacons take a moment
            std::thread::sleep(Duration::from_millis(2500));
        }
        fleet_snapshots(&[])
    } else {
        Vec::new()
    };
    Hubs { local, lan }
}

fn offers(hubs: &Hubs) -> (Vec<String>, bool) {
    let all: Vec<BoxSnapshot> = hubs.local.iter().chain(&hubs.lan).cloned().collect();
    let mut models: Vec<String> = fleet::retain_installed_for_domain(all.clone(), "image", "")
        .iter()
        .flat_map(|snapshot| snapshot.models.iter().map(|m| m.id.clone()))
        .collect();
    models.sort();
    models.dedup();
    let upscaler = !fleet::retain_installed_for_domain(all, "upscale", UPSCALER).is_empty();
    (models, upscaler)
}

// The worker.

/// One wallpaper to make.
#[derive(Clone, Debug)]
pub struct Job {
    pub dir: PathBuf,
    pub prompt: String,
    pub expanded: String,
    pub style: AiWallpaperStyle,
    pub model: String,
    pub width: u32,
    pub height: u32,
    pub upscale: bool,
    pub lan: bool,
    /// Asked for by a person, so it goes ahead of background work.
    pub interactive: bool,
    pub keep_newest: u32,
    pub in_use: String,
}

pub enum Command {
    Probe { lan: bool },
    Generate(Box<Job>),
    Cancel,
    List(PathBuf),
    Favorite { dir: PathBuf, path: String, on: bool },
    Delete { dir: PathBuf, path: String },
}

pub enum Event {
    Offers { models: Vec<String>, upscaler: bool, offline: Option<String> },
    Progress { permille: u16, stage: String },
    Done { path: String },
    Offline(String),
    Failed(String),
    Cancelled,
    Gallery(Vec<GalleryItem>),
}

struct Worker {
    commands: Receiver<Command>,
    events: Sender<Event>,
}

enum Ran {
    Done(Box<GenOutput>),
    Failed(String),
    Cancelled,
}

impl Worker {
    fn tell(&self, event: Event) {
        if self.events.send(event).is_ok() {
            SignalToUI::set_ui_signal();
        }
    }

    fn run(self) {
        while let Ok(command) = self.commands.recv() {
            match command {
                Command::Generate(job) => self.generate(*job),
                Command::Probe { lan } => {
                    let hubs = hubs(lan);
                    let (models, upscaler) = offers(&hubs);
                    let offline = choose(hubs.local.as_ref(), &hubs.lan, "image", "").err();
                    self.tell(Event::Offers { models, upscaler, offline });
                }
                other => self.gallery(other),
            }
        }
    }

    fn gallery(&self, command: Command) {
        let dir = match command {
            Command::List(dir) => dir,
            Command::Favorite { dir, path, on } => {
                set_favorite(&dir, &path, on);
                dir
            }
            Command::Delete { dir, path } => {
                delete(&dir, &path);
                dir
            }
            _ => return,
        };
        self.tell(Event::Gallery(load_gallery(&dir)));
    }

    /// Waits one poll, serving the gallery; true when the person cancelled.
    fn wait(&self) -> bool {
        match self.commands.recv_timeout(POLL) {
            Ok(Command::Cancel) => true,
            Ok(command) => {
                self.gallery(command);
                false
            }
            Err(RecvTimeoutError::Timeout) => false,
            // the desktop is going away
            Err(RecvTimeoutError::Disconnected) => true,
        }
    }

    fn drive(&self, job: &mut GenJob, plan: &Plan, domain: Domain, mut request: GenerateRequestJson) -> Ran {
        request.model = plan.model.clone();
        if plan.through_fleet {
            request.route = Some("fleet".into());
            request.route_domain = Some(domain.as_str().into());
        }
        if let Err(error) = job.start(domain, request, Want::Outputs { media: 1, text: 0 }) {
            return Ran::Failed(error);
        }
        loop {
            match job.poll() {
                JobPoll::Done(output) => return Ran::Done(Box::new(output)),
                JobPoll::Failed(error) => {
                    job.cancel();
                    return Ran::Failed(error);
                }
                JobPoll::Progress { permille, stage } => self.tell(Event::Progress { permille, stage }),
                JobPoll::Pending | JobPoll::Delta(_) | JobPoll::Chunk(_) => {}
            }
            if self.wait() {
                job.cancel_freeing();
                return Ran::Cancelled;
            }
        }
    }

    fn generate(&self, job: Job) {
        self.tell(Event::Progress { permille: 0, stage: "Looking for an AI Hub".into() });
        let hubs = hubs(job.lan);
        let plan = match choose(hubs.local.as_ref(), &hubs.lan, "image", &job.model) {
            Ok(plan) => plan,
            Err(reason) => return self.tell(Event::Offline(reason)),
        };
        let class = if job.interactive { "interactive" } else { "batch" };
        let seed = (Cx::time_now().max(0.0) * 1000.0) as u64;
        let request = GenerateRequestJson {
            prompt: Some(job.expanded.clone()),
            width: Some(job.width),
            height: Some(job.height),
            seed: Some(seed),
            queue_class: Some(class.into()),
            ..Default::default()
        };
        let mut running =
            GenJob::new(Arc::new(WallpaperRouter { local: plan.local.clone() }), process_origin("wm-wallpaper"));
        let output = match self.drive(&mut running, &plan, Domain::Image, request) {
            Ran::Done(output) => output,
            Ran::Failed(error) => return self.tell(Event::Failed(error)),
            Ran::Cancelled => return self.tell(Event::Cancelled),
        };
        let Some(mut picture) = output.artifacts.into_iter().next() else {
            return self.tell(Event::Failed("the node returned no picture".into()));
        };
        let _ = running.discard();
        if job.upscale {
            match self.upscale(&job, &hubs, &picture) {
                Ok(Some(larger)) => picture = larger,
                Ok(None) => return self.tell(Event::Cancelled),
                // the picture at its rendered size still is one
                Err(error) => log!("wm: wallpaper not upscaled: {error}"),
            }
        }
        let extension = match picture.content_type.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            other => return self.tell(Event::Failed(format!("the node returned {other}, not a picture"))),
        };
        let meta = Meta {
            prompt: job.prompt.clone(),
            style_preset: job.style,
            model: output.model,
            seed,
            width: job.width,
            height: job.height,
            created_unix: Cx::time_now().max(0.0) as u64,
            favorite: false,
        };
        match store(&job.dir, &picture.bytes, extension, &meta) {
            Ok(path) => {
                let path = path.to_string_lossy().into_owned();
                prune(&job.dir, job.keep_newest.max(1), &job.in_use);
                self.tell(Event::Gallery(load_gallery(&job.dir)));
                self.tell(Event::Done { path });
            }
            Err(error) => self.tell(Event::Failed(format!("the picture was not saved: {error}"))),
        }
    }

    /// `Ok(None)` when cancelled.
    fn upscale(&self, job: &Job, hubs: &Hubs, picture: &ArtifactBytes) -> Result<Option<ArtifactBytes>, String> {
        use makepad_ai_hub::makepad_base64::{base64_encode, BASE64_STANDARD};
        let plan = choose(hubs.local.as_ref(), &hubs.lan, "upscale", UPSCALER)?;
        self.tell(Event::Progress { permille: 950, stage: "Upscaling to 4K".into() });
        let request = GenerateRequestJson {
            input_b64: Some(String::from_utf8_lossy(&base64_encode(&picture.bytes, &BASE64_STANDARD)).into_owned()),
            queue_class: Some(if job.interactive { "interactive" } else { "batch" }.into()),
            ..Default::default()
        };
        let mut running =
            GenJob::new(Arc::new(WallpaperRouter { local: plan.local.clone() }), process_origin("wm-wallpaper"));
        match self.drive(&mut running, &plan, Domain::Upscale, request) {
            Ran::Done(output) => {
                let _ = running.discard();
                output.artifacts.into_iter().next().map(Some).ok_or_else(|| "no picture came back".into())
            }
            Ran::Failed(error) => Err(error),
            Ran::Cancelled => Ok(None),
        }
    }
}

// The desktop's side.

/// What the window manager knows when it asks for a wallpaper.
pub struct Display {
    pub width: f64,
    pub height: f64,
    pub dark: bool,
}

#[derive(Default)]
pub struct AiWallpaper {
    pub status: AiStatus,
    commands: Option<SyncSender<Command>>,
    events: Option<Receiver<Event>>,
    worker: Option<TaskHandle<()>>,
    /// The one timer of the schedule.
    pub timer: Timer,
    /// When the desktop started; `None` once the boot run is done.
    boot: Option<u64>,
    started: bool,
    last_try: u64,
    retry_at: u64,
    failures: u32,
    /// The job under way was the schedule's.
    scheduled: bool,
}

/// What an event asks of the window manager.
#[derive(Debug, Default, PartialEq)]
pub struct Effect {
    /// Put this picture up.
    pub apply: Option<String>,
    /// Tell the settings windows.
    pub push: bool,
}

impl AiWallpaper {
    fn send(&mut self, cx: &mut Cx, command: Command) -> bool {
        if self.commands.is_none() {
            let (commands, inbox) = mpsc::sync_channel(32);
            let (outbox, events) = mpsc::channel();
            let worker = Worker { commands: inbox, events: outbox };
            let options = ThreadOptions { name: Some("wm-ai-wallpaper".into()), ..Default::default() };
            match cx.thread_spawner().spawn_worker(options, move || worker.run()) {
                Ok(task) => {
                    self.worker = Some(task);
                    self.commands = Some(commands);
                    self.events = Some(events);
                }
                Err(error) => {
                    log!("wm: no wallpaper worker: {error}");
                    return false;
                }
            }
        }
        let sent = self.commands.as_ref().is_some_and(|c| c.try_send(command).is_ok());
        if !sent {
            log!("wm: the wallpaper worker is busy; the request was dropped");
        }
        sent
    }

    /// The events the worker has for the desktop.
    pub fn take_events(&mut self) -> Vec<Event> {
        self.events.as_ref().map(|events| events.try_iter().collect()).unwrap_or_default()
    }

    pub fn on_event(&mut self, event: Event, now: u64) -> Effect {
        let mut effect = Effect { apply: None, push: true };
        let generating = self.status.state == AiState::Generating;
        match event {
            Event::Offers { models, upscaler, offline } => {
                self.status.models = models;
                self.status.upscaler = upscaler;
                if !generating {
                    self.status.state = if offline.is_some() { AiState::Offline } else { AiState::Ready };
                    self.status.message = offline.unwrap_or_default();
                }
            }
            Event::Progress { permille, stage } => {
                // a percent or a new stage is worth telling
                effect.push = !generating
                    || self.status.stage != stage
                    || (permille as u32).abs_diff(self.status.permille) >= 10;
                if effect.push {
                    self.status.state = AiState::Generating;
                    self.status.permille = permille as u32;
                    self.status.stage = stage;
                }
            }
            Event::Done { path } => {
                self.settle(AiState::Ready, String::new());
                self.failures = 0;
                self.retry_at = 0;
                self.boot = None;
                effect.apply = Some(path);
            }
            Event::Cancelled => {
                self.settle(AiState::Ready, String::new());
                // the schedule does not start again right after a person stopped it
                self.retry_at = now + CANCEL_SECS;
                self.boot = None;
            }
            Event::Offline(reason) => self.fail(AiState::Offline, reason, now),
            Event::Failed(reason) => self.fail(AiState::Failed, reason, now),
            Event::Gallery(gallery) => self.status.gallery = gallery,
        }
        effect
    }

    fn settle(&mut self, state: AiState, message: String) {
        self.status.state = state;
        self.status.message = message;
        self.status.stage.clear();
        self.status.permille = 0;
    }

    fn fail(&mut self, state: AiState, reason: String, now: u64) {
        log!("wm: no new wallpaper: {reason}");
        self.settle(state, reason);
        if self.scheduled {
            self.failures += 1;
            self.retry_at = now + retry_delay(self.failures);
        }
    }

    /// The first look at the gallery, and the boot time.
    pub fn start(&mut self, cx: &mut Cx, settings: &OsSettings) {
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        // Only a schedule that already says so runs at this boot.
        self.boot = (settings.wallpaper.ai.schedule == AiWallpaperSchedule::OnBoot)
            .then(|| Cx::time_now().max(0.0) as u64);
        let Some(pictures) = pictures_dir() else { return };
        self.status.pictures_dir = pictures.to_string_lossy().into_owned();
        // A desktop that never asked for a wallpaper starts no worker.
        if settings.wallpaper.ai.schedule != AiWallpaperSchedule::Off || gallery_dir(&pictures).is_dir() {
            self.send(cx, Command::List(gallery_dir(&pictures)));
        }
    }

    pub fn probe(&mut self, cx: &mut Cx, settings: &OsSettings) {
        if let Some(pictures) = pictures_dir() {
            self.send(cx, Command::List(gallery_dir(&pictures)));
        }
        if !settings.privacy_ai.ai_hub_enabled {
            self.settle(AiState::Offline, "AI Hub is turned off in settings.".into());
        } else if self.status.state != AiState::Generating {
            self.send(cx, Command::Probe { lan: settings.privacy_ai.allow_lan_models });
        }
    }

    /// Asks for a wallpaper; false when one is on the way or none can be.
    pub fn generate(&mut self, cx: &mut Cx, settings: &OsSettings, display: &Display, scheduled: bool) -> bool {
        if self.status.state == AiState::Generating {
            return false;
        }
        let now = Cx::time_now().max(0.0) as u64;
        self.scheduled = scheduled;
        self.last_try = now;
        let Some(pictures) = pictures_dir() else {
            self.fail(AiState::Offline, "this build has nowhere to keep pictures.".into(), now);
            return false;
        };
        if !settings.privacy_ai.ai_hub_enabled {
            self.fail(AiState::Offline, "AI Hub is turned off in settings.".into(), now);
            return false;
        }
        let ai = &settings.wallpaper.ai;
        let (width, height) = resolution(display.width, display.height);
        let hour = scheduled.then(|| (now as i64 + local_offset(now)).rem_euclid(86_400) as u32 / 3600);
        let in_use = match &settings.wallpaper.source {
            WallpaperSource::AiGenerated(path) => path.clone(),
            _ => String::new(),
        };
        let job = Job {
            dir: gallery_dir(&pictures),
            prompt: ai.prompt.clone(),
            expanded: expand_prompt(ai, display.dark, hour),
            style: ai.style_preset,
            model: ai.model.clone(),
            width,
            height,
            upscale: ai.upscale_4k && display.width > UPSCALE_ABOVE,
            lan: settings.privacy_ai.allow_lan_models,
            interactive: !scheduled,
            keep_newest: ai.max_history_unfavorited,
            in_use,
        };
        let sent = self.send(cx, Command::Generate(Box::new(job)));
        if sent {
            self.status.state = AiState::Generating;
            self.status.message.clear();
            self.status.permille = 0;
            self.status.stage = "Starting".into();
        }
        sent
    }

    pub fn cancel(&mut self, cx: &mut Cx) {
        if self.status.state == AiState::Generating {
            self.send(cx, Command::Cancel);
        }
    }

    pub fn favorite(&mut self, cx: &mut Cx, path: String, on: bool) {
        if let Some(pictures) = pictures_dir() {
            self.send(cx, Command::Favorite { dir: gallery_dir(&pictures), path, on });
        }
    }

    pub fn delete(&mut self, cx: &mut Cx, path: String) {
        if let Some(pictures) = pictures_dir() {
            self.send(cx, Command::Delete { dir: gallery_dir(&pictures), path });
        }
    }

    /// Sets the timer for the next scheduled run.
    pub fn arm(&mut self, cx: &mut Cx, ai: &AiWallpaperSettings) {
        cx.stop_timer(self.timer);
        self.timer = Timer::empty();
        let now = Cx::time_now().max(0.0) as u64;
        if let Some(at) = self.due(ai, now) {
            self.timer = cx.start_timeout(at.saturating_sub(now).max(1) as f64);
        }
    }

    fn due(&self, ai: &AiWallpaperSettings, now: u64) -> Option<u64> {
        // a minute past the last try, so one time of day runs once
        let after = now.max(if self.last_try == 0 { 0 } else { self.last_try + 60 });
        next_fire(ai.schedule, after, ai.last_generated_unix, local_offset(now), self.boot)
            .map(|at| at.max(self.retry_at))
    }

    /// The timer fired: whether to generate now. A deferred run waits.
    pub fn fired(&mut self, defer: bool) -> bool {
        let now = Cx::time_now().max(0.0) as u64;
        if defer {
            self.retry_at = now + DEFER_SECS;
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AiWallpaperSchedule as S;

    #[test]
    fn the_size_is_the_nearest_shape_in_multiples_of_64() {
        for (display, size) in [
            ((3840.0, 2160.0), (1344, 768)),
            ((2560.0, 1600.0), (1216, 768)),
            ((3440.0, 1440.0), (1536, 640)),
            ((2256.0, 1504.0), (1280, 832)),
            ((1600.0, 1200.0), (1152, 896)),
            ((1080.0, 1920.0), (768, 1344)),
            ((0.0, 0.0), (1344, 768)),
        ] {
            let got = resolution(display.0, display.1);
            assert_eq!(got, size, "{display:?}");
            assert_eq!((got.0 % 64, got.1 % 64), (0, 0));
        }
    }

    #[test]
    fn the_prompt_takes_the_style_and_the_light() {
        let mut ai = AiWallpaperSettings { prompt: "  a quiet fjord ".into(), ..Default::default() };
        ai.style_preset = AiWallpaperStyle::AlpineLandscape;
        let dark = expand_prompt(&ai, true, None);
        assert!(dark.starts_with("a quiet fjord, sweeping alpine landscape"), "{dark}");
        assert!(dark.contains("evening light") && !dark.contains("daylight"));
        assert!(expand_prompt(&ai, false, Some(18)).contains("daylight, light tones, golden hour light"));
        ai.match_appearance = false;
        ai.style_preset = AiWallpaperStyle::Custom;
        assert_eq!(expand_prompt(&ai, true, None), "a quiet fjord, desktop wallpaper, no text, no watermark");
    }

    #[test]
    fn the_schedule_finds_its_next_time() {
        // 20 000 days after the epoch, 23:00 local at UTC+2
        let day = 20_000 * 86_400;
        let now = day + 21 * 3600;
        let at = |schedule, last| next_fire(schedule, now, last, 7200, Some(now - 5));
        assert_eq!(at(S::Off, 0), None);
        assert_eq!(at(S::OnBoot, 0), Some(now + 10));
        assert_eq!(next_fire(S::OnBoot, now, 0, 0, None), None);
        assert_eq!(at(S::Hourly, 0), Some(now));
        assert_eq!(at(S::Hourly, now - 600), Some(now + 3000));
        assert_eq!(at(S::Hourly, now - 90_000), Some(now));
        assert_eq!(at(S::Daily, now - 3600), Some(now + 82_800));
        // past midnight local: 00:30 is 90 minutes away, 23:00 is now
        assert_eq!(at(S::TimeOfDay { hour: 0, minute: 30 }, 0), Some(now + 5400));
        assert_eq!(at(S::TimeOfDay { hour: 23, minute: 0 }, 0), Some(now));
        assert_eq!(next_fire(S::TimeOfDay { hour: 23, minute: 0 }, now + 60, 0, 7200, None), Some(now + 86_400));
        assert!(should_defer(Some((20, false)), false) && should_defer(None, true));
        assert!(!should_defer(Some((20, true)), false) && !should_defer(Some((60, false)), false));
        assert_eq!((retry_delay(1), retry_delay(2), retry_delay(40)), (300, 600, 6 * 3600));
    }

    #[test]
    fn the_gallery_round_trips_and_pruning_keeps_favourites() {
        let dir = std::env::temp_dir().join(format!("makepad-wm-wallpapers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let keep = |created_unix, favorite| {
            let meta = Meta { prompt: "Sea & sky".into(), created_unix, favorite, ..Default::default() };
            store(&dir, b"picture", "png", &meta).unwrap().to_string_lossy().into_owned()
        };
        let (old_favorite, old, in_use, new) = (keep(1, true), keep(2, false), keep(3, false), keep(4, false));
        assert!(old.ends_with("2-sea-sky.png"), "{old}");
        let twin = keep(4, false);
        assert_ne!(twin, new);
        assert_eq!(load_gallery(&dir).len(), 5);
        assert_eq!(read_meta(&owned(&dir, &new).unwrap()).unwrap().prompt, "Sea & sky");

        prune(&dir, 1, &in_use);
        let left: Vec<String> = load_gallery(&dir).into_iter().map(|i| i.path).collect();
        assert!(left.contains(&old_favorite) && left.contains(&in_use) && !left.contains(&old), "{left:?}");
        assert_eq!(left.len(), 3);
        prune(&dir, 0, "");
        assert_eq!(load_gallery(&dir).into_iter().map(|i| i.path).collect::<Vec<_>>(), [old_favorite.clone()]);

        // only the gallery's own pictures can be touched
        let outside = dir.parent().unwrap().join("elsewhere.png");
        assert!(!delete(&dir, &outside.to_string_lossy()));
        assert!(!delete(&dir, &dir.join("../x.png").to_string_lossy()));
        assert!(set_favorite(&dir, &old_favorite, false) && delete(&dir, &old_favorite));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_a_hub_the_wallpaper_in_use_stays() {
        let reason = choose(None, &[], "image", "").unwrap_err();
        assert!(reason.contains("no AI Hub is running"), "{reason}");
        let empty = BoxSnapshot::new("http://127.0.0.1:1");
        assert!(choose(Some(&empty), &[], "image", "").unwrap_err().contains("has an image model installed"));

        let mut desk = AiWallpaper { scheduled: true, ..Default::default() };
        desk.status.state = AiState::Generating;
        let effect = desk.on_event(Event::Offline(reason.clone()), 1000);
        assert_eq!(effect, Effect { apply: None, push: true });
        assert_eq!((desk.status.state, desk.status.message.as_str()), (AiState::Offline, reason.as_str()));
        assert_eq!(desk.retry_at, 1300);
        assert_eq!(desk.on_event(Event::Done { path: "/new.png".into() }, 2000).apply.as_deref(), Some("/new.png"));
        assert_eq!((desk.status.state, desk.retry_at), (AiState::Ready, 0));
        desk.on_event(Event::Cancelled, 3000);
        assert_eq!(desk.retry_at, 3000 + CANCEL_SECS);
    }
}
