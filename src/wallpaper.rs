use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use image::{ImageBuffer, ImageFormat, Rgb};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, RECT, S_FALSE},
        System::Com::{
            CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        },
        UI::Shell::{
            DESKTOP_WALLPAPER_POSITION, DWPOS_CENTER, DWPOS_FILL, DWPOS_FIT, DWPOS_STRETCH,
            DWPOS_TILE, DesktopWallpaper, IDesktopWallpaper,
        },
        UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        },
    },
    core::{BOOL, Interface, PCWSTR, PWSTR},
};

use crate::{
    config::{AppConfig, FitMode, MonitorConfig, Paths, SlideshowTransition, WallpaperMode},
    crossfade::{self, Canvas, Crossfade, FadeOverlay, Update},
    desktop_overlay::{self, DesktopOverlay},
    monitor_registry::MonitorRegistry,
    slideshow::{Candidates, Lifecycle, Slideshow, is_supported_image},
};

pub use crate::monitor_registry::Monitor as MonitorInfo;

#[derive(Debug)]
pub enum Command {
    Apply {
        monitor_id: String,
        mode: WallpaperMode,
    },
    ApplyFit(FitMode),
    Refresh,
    Next(String),
    NextAll,
    SetLaunchAtLogin(bool),
    Stop,
}

#[derive(Clone, Debug)]
pub enum Event {
    State {
        monitors: Vec<MonitorInfo>,
        config: AppConfig,
    },
    Status(String),
    Busy(bool),
}

pub fn spawn(
    paths: Paths,
    config: AppConfig,
    event_tx: Sender<Event>,
) -> (Sender<Command>, thread::JoinHandle<()>) {
    let (command_tx, command_rx) = mpsc::channel();
    let worker = thread::spawn(move || match WindowsWallpaper::new() {
        Ok(backend) => {
            let effects = RuntimeEffects {
                config_file: paths.config_file,
                event_tx,
            };
            let mut controller =
                WallpaperController::new(backend, effects, paths.color_cache, config);
            controller.transition_cache = paths.transition_cache;
            controller.run(command_rx)
        }
        Err(error) => {
            let _ = event_tx.send(Event::Status(format!(
                "Windows wallpaper API unavailable: {error}"
            )));
        }
    });
    (command_tx, worker)
}

trait ControllerEffects {
    fn now(&self) -> Instant;
    fn save(&self, config: &AppConfig) -> Result<(), String>;
    fn publish(&self, event: Event);
}

struct RuntimeEffects {
    config_file: PathBuf,
    event_tx: Sender<Event>,
}

impl ControllerEffects for RuntimeEffects {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn save(&self, config: &AppConfig) -> Result<(), String> {
        config
            .save(&self.config_file)
            .map_err(|error| format!("Cannot save settings: {error}"))
    }

    fn publish(&self, event: Event) {
        let _ = self.event_tx.send(event);
    }
}

trait WallpaperBackend {
    type Overlay: FadeOverlay;

    fn create_overlay(&self, rect: RECT) -> Result<Self::Overlay, String>;
    fn monitors(&self) -> Result<Vec<MonitorInfo>, String>;
    fn monitor_is_attached(&self, monitor_id: &str) -> Result<bool, String>;
    fn set_wallpaper(&self, monitor_id: &str, path: &Path) -> Result<(), String>;
    fn set_fit(&self, fit: FitMode) -> Result<(), String>;
    fn canvas(&self, monitor_id: &str, fit: FitMode) -> Result<Canvas, String>;
    fn client_area_animations(&self) -> bool;
}

struct WindowsWallpaper {
    api: IDesktopWallpaper,
}

impl WindowsWallpaper {
    fn new() -> Result<Self, String> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(|error| error.to_string())?;
            let api = match CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) {
                Ok(api) => api,
                Err(error) => {
                    CoUninitialize();
                    return Err(error.to_string());
                }
            };
            Ok(Self { api })
        }
    }
    fn attached_rect(&self, monitor: &[u16]) -> Result<Option<RECT>, String> {
        let mut rect = RECT::default();
        // SAFETY: The interface is live on this COM apartment, monitor is NUL-terminated
        // by wide(), and rect is writable for the duration of the call.
        let result = unsafe {
            (Interface::vtable(&self.api).GetMonitorRECT)(
                Interface::as_raw(&self.api),
                PCWSTR(monitor.as_ptr()),
                &mut rect,
            )
        };
        // The generated wrapper maps both S_OK and S_FALSE to Ok, losing the attachment status.
        if result == S_FALSE || result == E_INVALIDARG {
            return Ok(None);
        }
        result.ok().map_err(|error| error.to_string())?;
        Ok((rect.right > rect.left && rect.bottom > rect.top).then_some(rect))
    }
}

impl Drop for WindowsWallpaper {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn path_wide(value: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn collect_monitors(
    count: u32,
    mut discover: impl FnMut(u32) -> Result<Option<MonitorInfo>, String>,
) -> Vec<MonitorInfo> {
    let mut monitors = Vec::with_capacity(count as usize);
    for index in 0..count {
        if let Ok(Some(monitor)) = discover(index) {
            monitors.push(monitor);
        }
    }
    monitors
}

unsafe fn take_pwstr(value: PWSTR) -> Result<String, String> {
    let result = unsafe { value.to_string() }.map_err(|error| error.to_string());
    unsafe { CoTaskMemFree(Some(value.as_ptr().cast())) };
    result
}

impl WallpaperBackend for WindowsWallpaper {
    type Overlay = DesktopOverlay;

    fn create_overlay(&self, rect: RECT) -> Result<Self::Overlay, String> {
        DesktopOverlay::new(rect)
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
        unsafe {
            let count = self
                .api
                .GetMonitorDevicePathCount()
                .map_err(|error| error.to_string())?;
            Ok(collect_monitors(count, |index| {
                let id = take_pwstr(
                    self.api
                        .GetMonitorDevicePathAt(index)
                        .map_err(|error| error.to_string())?,
                )?;
                let id_wide = wide(&id);
                let Some(RECT {
                    left,
                    top,
                    right,
                    bottom,
                }) = self.attached_rect(&id_wide)?
                else {
                    return Ok(None);
                };
                let wallpaper = self
                    .api
                    .GetWallpaper(PCWSTR(id_wide.as_ptr()))
                    .ok()
                    .and_then(|value| take_pwstr(value).ok())
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                let primary = left == 0 && top == 0;
                Ok(Some(MonitorInfo {
                    id,
                    name: format!(
                        "Display {}{}",
                        index + 1,
                        if primary { " · Primary" } else { "" }
                    ),
                    detail: format!("{} × {}", right - left, bottom - top),
                    current_wallpaper: wallpaper,
                    available: true,
                }))
            }))
        }
    }

    fn monitor_is_attached(&self, monitor_id: &str) -> Result<bool, String> {
        Ok(self.attached_rect(&wide(monitor_id))?.is_some())
    }

    fn set_wallpaper(&self, monitor_id: &str, path: &Path) -> Result<(), String> {
        let monitor = wide(monitor_id);
        let path = path_wide(path);
        unsafe {
            self.api
                .SetWallpaper(PCWSTR(monitor.as_ptr()), PCWSTR(path.as_ptr()))
                .map_err(|error| error.to_string())
        }
    }

    fn set_fit(&self, fit: FitMode) -> Result<(), String> {
        let position: DESKTOP_WALLPAPER_POSITION = match fit {
            FitMode::Fill => DWPOS_FILL,
            FitMode::Fit => DWPOS_FIT,
            FitMode::Stretch => DWPOS_STRETCH,
            FitMode::Center => DWPOS_CENTER,
            FitMode::Tile => DWPOS_TILE,
        };
        unsafe {
            self.api
                .SetPosition(position)
                .map_err(|error| error.to_string())
        }
    }
    fn canvas(&self, monitor_id: &str, fit: FitMode) -> Result<Canvas, String> {
        let id = wide(monitor_id);
        let rect = self
            .attached_rect(&id)?
            .ok_or("The selected monitor is disconnected")?;
        let color = unsafe { self.api.GetBackgroundColor() }.map_err(|error| error.to_string())?;
        let [red, green, blue, _] = color.0.to_le_bytes();
        Ok(Canvas {
            rect,
            background: [red, green, blue],
            fit,
        })
    }

    fn client_area_animations(&self) -> bool {
        let mut enabled = BOOL(0);
        let result = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut enabled as *mut BOOL).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        result.is_err() || enabled.as_bool()
    }
}

struct PendingAdvance<O> {
    fade: Crossfade,
    overlay: Option<O>,
    target: PathBuf,
    candidates: Candidates,
    announce: bool,
}

struct WallpaperController<B: WallpaperBackend, E: ControllerEffects> {
    backend: B,
    effects: E,
    color_cache: PathBuf,
    transition_cache: PathBuf,
    active: BTreeMap<String, PendingAdvance<B::Overlay>>,
    handoffs: BTreeMap<String, (Instant, B::Overlay)>,
    interrupted: HashSet<String>,
    config: AppConfig,
    registry: MonitorRegistry,
    slideshows: Lifecycle,
}

impl<B: WallpaperBackend, E: ControllerEffects> WallpaperController<B, E> {
    fn new(backend: B, effects: E, color_cache: PathBuf, config: AppConfig) -> Self {
        Self {
            backend,
            effects,
            color_cache,
            transition_cache: PathBuf::new(),
            active: BTreeMap::new(),
            handoffs: BTreeMap::new(),
            interrupted: HashSet::new(),
            config,
            registry: MonitorRegistry::default(),
            slideshows: Lifecycle::default(),
        }
    }

    fn run(mut self, command_rx: Receiver<Command>) {
        if let Err(error) = self.refresh(true, true) {
            self.status(error);
        }

        if let Err(error) = crossfade::clear_legacy_frames(&self.transition_cache) {
            self.status(format!("Cannot clear the transition cache: {error}"));
        }
        let mut next_monitor_poll = self.effects.now() + Duration::from_secs(5);
        loop {
            // The controller thread owns the transition windows and dispatches their messages.
            desktop_overlay::dispatch_messages();
            let timeout = if self.active.is_empty() && self.handoffs.is_empty() {
                Duration::from_millis(500)
            } else {
                crossfade::POLL_INTERVAL
            };
            match command_rx.recv_timeout(timeout) {
                Ok(command) => {
                    if !self.handle(command) {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.finalize_all();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            self.tick(&mut next_monitor_poll);
        }
        let stop_at = Instant::now() + crossfade::HANDOFF_TIME;
        while !self.handoffs.is_empty() && Instant::now() < stop_at {
            desktop_overlay::dispatch_messages();
            let now = self.effects.now();
            self.handoffs.retain(|_, (until, _)| now < *until);
            if !self.handoffs.is_empty() {
                thread::sleep(crossfade::POLL_INTERVAL);
            }
        }
    }

    fn tick(&mut self, next_monitor_poll: &mut Instant) {
        let now = self.effects.now();
        if now >= *next_monitor_poll {
            if let Err(error) = self.refresh(false, false) {
                self.status(error);
            }
            *next_monitor_poll = now + Duration::from_secs(5);
        }
        self.advance_crossfades(now);
        for id in self.slideshows.due(now) {
            self.advance(&id, false);
        }
    }

    fn handle(&mut self, command: Command) -> bool {
        match command {
            Command::Apply { monitor_id, mode } => self.apply(monitor_id, mode),
            Command::ApplyFit(fit) => self.apply_fit(fit),
            Command::Refresh => {
                if let Err(error) = self.refresh(false, true) {
                    self.status(error);
                }
            }
            Command::Next(id) => self.advance(&id, true),
            Command::NextAll => {
                let ids: Vec<_> = self
                    .config
                    .monitors
                    .iter()
                    .filter(|(_, config)| matches!(config.mode, WallpaperMode::Slideshow { .. }))
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    self.advance(&id, false);
                }
                self.publish();
            }
            Command::SetLaunchAtLogin(enabled) => {
                self.config.launch_at_login = enabled;
                if let Err(error) = self.save_config() {
                    self.status(error);
                }
                self.publish();
            }
            Command::Stop => {
                self.finalize_all();
                return false;
            }
        }
        true
    }

    fn cancel_disconnected(&mut self, id: &str) {
        if self.active.remove(id).is_some() {
            self.interrupted.insert(id.to_owned());
        }
        self.handoffs.remove(id);
        self.slideshows.cancel(id);
    }

    fn confirm_attached(&mut self, id: &str) -> bool {
        match self.backend.monitor_is_attached(id) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => self.status(format!("Cannot check the monitor connection: {error}")),
        }

        // If a native wallpaper write raced the disconnect, reconnect must restore the
        // committed image instead of trusting the wallpaper path returned by Windows.
        self.interrupted.insert(id.to_owned());
        self.cancel_disconnected(id);
        self.registry.disconnect(id);
        self.publish();
        false
    }

    fn refresh(&mut self, restore_all: bool, force_publish: bool) -> Result<(), String> {
        let current = self.backend.monitors()?;
        let reconciliation = self.registry.reconcile(current);
        for id in reconciliation.newly_disconnected {
            self.cancel_disconnected(&id);
        }
        let restored: Vec<_> = if restore_all {
            self.config
                .monitors
                .keys()
                .filter(|id| self.registry.is_connected(id))
                .filter(|id| self.config.monitors.contains_key(*id))
                .cloned()
                .collect()
        } else {
            reconciliation
                .newly_connected
                .iter()
                .filter(|id| self.config.monitors.contains_key(*id))
                .cloned()
                .collect()
        };
        let restored_any = !restored.is_empty();
        for id in restored {
            if let Some(config) = self.config.monitors.get(&id).cloned() {
                self.apply_existing(&id, config);
            }
        }
        if force_publish || restore_all || reconciliation.topology_changed || restored_any {
            self.publish();
        }
        Ok(())
    }

    fn apply(&mut self, monitor_id: String, mode: WallpaperMode) {
        self.effects.publish(Event::Busy(true));
        let result = self.validate_and_apply(&monitor_id, mode);
        match result {
            Ok(()) => self.status("Wallpaper applied"),
            Err(error) => self.status(error),
        }
        self.effects.publish(Event::Busy(false));
        self.publish();
    }

    fn validate_and_apply(&mut self, monitor_id: &str, mode: WallpaperMode) -> Result<(), String> {
        if self
            .config
            .monitors
            .get(monitor_id)
            .is_some_and(|config| config.mode == mode)
        {
            return Ok(());
        }
        if !self.registry.is_connected(monitor_id) {
            return Err("The selected monitor is disconnected".into());
        }
        let mut monitor_config = MonitorConfig {
            mode: mode.clone(),
            current_image: None,
            remaining_shuffle_deck: Vec::new(),
        };
        match &mode {
            WallpaperMode::Picture { path } => {
                if !path.is_file() || !is_supported_image(path) {
                    return Err("Choose an existing JPEG, PNG, or BMP image".into());
                }
                self.backend.set_wallpaper(monitor_id, path)?;
                monitor_config.current_image = Some(path.clone());
                self.slideshows.cancel(monitor_id);
            }
            WallpaperMode::Color { rgb } => {
                let path = self.color_file(*rgb)?;
                self.backend.set_wallpaper(monitor_id, &path)?;
                monitor_config.current_image = Some(path);
                self.slideshows.cancel(monitor_id);
            }
            WallpaperMode::Slideshow {
                folder,
                interval_seconds,
                order,
                ..
            } => {
                let same_folder = self.config.monitors.get(monitor_id).and_then(|config| {
                    if let WallpaperMode::Slideshow { folder: saved, .. } = &config.mode
                        && crate::slideshow::windows_paths_equal(saved, folder)
                    {
                        Some(config.clone())
                    } else {
                        None
                    }
                });
                let slideshow = if let Some(saved) = same_folder {
                    let mut slideshow = Slideshow {
                        folder: folder.clone(),
                        interval_seconds: *interval_seconds,
                        order: *order,
                        current_image: saved.current_image,
                        remaining_deck: saved.remaining_shuffle_deck,
                    };
                    self.slideshows
                        .reconfigure(monitor_id, &mut slideshow, self.effects.now())?;
                    slideshow
                } else {
                    let backend = &self.backend;
                    self.slideshows.start(
                        monitor_id,
                        folder.clone(),
                        *interval_seconds,
                        *order,
                        self.effects.now(),
                        |path| backend.set_wallpaper(monitor_id, path),
                    )?
                };
                monitor_config.current_image = slideshow.current_image;
                monitor_config.remaining_shuffle_deck = slideshow.remaining_deck;
            }
        }
        self.active.remove(monitor_id);
        self.handoffs.remove(monitor_id);
        self.config
            .monitors
            .insert(monitor_id.to_string(), monitor_config);
        self.save_config()
    }

    fn apply_existing(&mut self, monitor_id: &str, config: MonitorConfig) {
        match config.mode.clone() {
            WallpaperMode::Picture { path } => {
                if path.is_file() {
                    if let Err(error) = self.backend.set_wallpaper(monitor_id, &path) {
                        self.status(error);
                    }
                } else {
                    self.status(format!("Saved wallpaper is missing: {}", path.display()));
                }
            }
            WallpaperMode::Color { rgb } => match self.color_file(rgb) {
                Ok(path) => {
                    if let Err(error) = self.backend.set_wallpaper(monitor_id, &path) {
                        self.status(error);
                    }
                }
                Err(error) => self.status(error),
            },
            WallpaperMode::Slideshow {
                folder,
                interval_seconds,
                order,
                ..
            } => {
                let mut slideshow = Slideshow {
                    folder,
                    interval_seconds,
                    order,
                    current_image: config.current_image,
                    remaining_deck: config.remaining_shuffle_deck,
                };
                let backend = &self.backend;
                let current_wallpaper = self.registry.current_wallpaper(monitor_id);
                let was_interrupted = self.interrupted.remove(monitor_id)
                    || current_wallpaper
                        .and_then(|path| path.parent())
                        .is_some_and(|parent| {
                            crate::slideshow::windows_paths_equal(parent, &self.transition_cache)
                        });
                let restored = slideshow.current_image.clone().filter(|path| {
                    was_interrupted && backend.set_wallpaper(monitor_id, path).is_ok()
                });
                let current_wallpaper = restored.as_ref().or(current_wallpaper);
                match self.slideshows.restore(
                    monitor_id,
                    &mut slideshow,
                    current_wallpaper.map(PathBuf::as_path),
                    self.effects.now(),
                    |path| backend.set_wallpaper(monitor_id, path),
                ) {
                    Ok(()) => {
                        if let Some(saved) = self.config.monitors.get_mut(monitor_id) {
                            saved.current_image = slideshow.current_image;
                            saved.remaining_shuffle_deck = slideshow.remaining_deck;
                        }
                        if let Err(error) = self.save_config() {
                            self.status(error);
                        }
                    }
                    Err(error) => self.status(error),
                }
            }
        }
    }

    fn advance(&mut self, monitor_id: &str, announce: bool) {
        if !self.registry.is_connected(monitor_id) || !self.confirm_attached(monitor_id) {
            return;
        }
        self.finalize(monitor_id, None);
        if !self.registry.is_connected(monitor_id) {
            return;
        }
        let Some(config) = self.config.monitors.get(monitor_id) else {
            return;
        };
        let WallpaperMode::Slideshow {
            folder,
            interval_seconds,
            order,
            transition,
        } = &config.mode
        else {
            self.status("The selected monitor is not using a slideshow");
            return;
        };
        let now = self.effects.now();
        let slideshow = Slideshow {
            folder: folder.clone(),
            interval_seconds: *interval_seconds,
            order: *order,
            current_image: config.current_image.clone(),
            remaining_deck: config.remaining_shuffle_deck.clone(),
        };
        let mut candidates = match self.slideshows.candidates(&slideshow) {
            Ok(candidates) => candidates,
            Err(error) => {
                self.slideshows.cancel(monitor_id);
                self.status(error);
                return;
            }
        };
        let Some(target) = candidates.next() else {
            self.slideshows.cancel(monitor_id);
            self.status("No slideshow image could be applied");
            return;
        };
        self.slideshows
            .schedule(monitor_id, now, slideshow.interval_seconds);

        let mut warning = None;
        if let SlideshowTransition::Crossfade { duration_ms } = transition
            && let Some(current) = slideshow.current_image
            && !crate::slideshow::windows_paths_equal(&current, &target)
            && self.backend.client_area_animations()
        {
            let fade = self
                .backend
                .canvas(monitor_id, self.config.shared_fit)
                .and_then(|canvas| {
                    Crossfade::start(
                        current,
                        target.clone(),
                        canvas,
                        Duration::from_millis((*duration_ms).clamp(200, 5000)),
                    )
                });
            match fade {
                Ok(fade) => {
                    self.active.insert(
                        monitor_id.to_owned(),
                        PendingAdvance {
                            fade,
                            overlay: None,
                            target,
                            candidates,
                            announce,
                        },
                    );
                    return;
                }
                Err(error) => warning = Some(error),
            }
        }
        self.install_target(monitor_id, target, candidates, announce, warning);
        self.handoffs.remove(monitor_id);
    }

    fn advance_crossfades(&mut self, now: Instant) {
        let ids: Vec<_> = self.active.keys().cloned().collect();
        for id in ids {
            if !self.confirm_attached(&id) {
                continue;
            }
            let pending = self.active.get_mut(&id).unwrap();
            let rect = pending.fade.rect;
            match pending.fade.advance(now) {
                Ok(Update::Waiting) => {}
                Ok(Update::Frame(frame)) => {
                    let result = if let Some(overlay) = &mut pending.overlay {
                        overlay.present(frame)
                    } else {
                        self.backend.create_overlay(rect).and_then(|mut overlay| {
                            overlay.present(frame)?;
                            pending.overlay = Some(overlay);
                            Ok(())
                        })
                    };
                    if let Err(error) = result {
                        self.finalize(&id, Some(error));
                    } else {
                        self.handoffs.remove(&id);
                    }
                }
                Ok(Update::Finished) => self.finalize(&id, None),
                Err(error) => self.finalize(&id, Some(error)),
            }
        }
        self.handoffs.retain(|_, (until, _)| now < *until);
    }

    fn finalize(&mut self, monitor_id: &str, mut warning: Option<String>) {
        if !self.active.contains_key(monitor_id) || !self.confirm_attached(monitor_id) {
            return;
        }
        let Some(PendingAdvance {
            fade,
            mut overlay,
            target,
            candidates,
            announce,
        }) = self.active.remove(monitor_id)
        else {
            return;
        };

        if warning.is_none()
            && let (Some(window), Some(frame)) = (&mut overlay, fade.final_frame())
            && let Err(error) = window.present(frame)
        {
            warning = Some(error);
        }
        if warning.is_some() {
            overlay = None;
        }

        let installed =
            self.install_target(monitor_id, target.clone(), candidates, announce, warning);
        self.handoffs.remove(monitor_id);
        if installed && self.config.monitors[monitor_id].current_image.as_ref() == Some(&target) {
            if let Some(overlay) = overlay {
                // Explorer may present the image later than SetWallpaper returns.
                self.handoffs.insert(
                    monitor_id.to_owned(),
                    (self.effects.now() + crossfade::HANDOFF_TIME, overlay),
                );
            }
        } else if !installed
            && self.registry.is_connected(monitor_id)
            && self.confirm_attached(monitor_id)
            && let Some(path) = self.config.monitors[monitor_id].current_image.as_deref()
        {
            let _ = self.backend.set_wallpaper(monitor_id, path);
        }
    }

    fn finalize_all(&mut self) {
        let ids: Vec<_> = self.active.keys().cloned().collect();
        for id in ids {
            self.finalize(&id, None);
        }
    }

    fn install_target(
        &mut self,
        monitor_id: &str,
        mut target: PathBuf,
        mut candidates: Candidates,
        announce: bool,
        warning: Option<String>,
    ) -> bool {
        loop {
            if !self.confirm_attached(monitor_id) {
                return false;
            }
            let installed = self.backend.set_wallpaper(monitor_id, &target).is_ok();
            if !self.confirm_attached(monitor_id) {
                return false;
            }
            if installed {
                let config = self.config.monitors.get_mut(monitor_id).unwrap();
                config.current_image = Some(target);
                config.remaining_shuffle_deck = candidates.into_deck();
                if let Err(error) = self.save_config() {
                    self.status(error);
                } else if announce && warning.is_none() {
                    self.status("Wallpaper advanced");
                }
                if let Some(error) = warning {
                    self.status(format!("Crossfade skipped: {error}"));
                }
                self.publish();
                return true;
            }
            let Some(next) = candidates.next() else {
                self.slideshows.cancel(monitor_id);
                if let Some(error) = warning {
                    self.status(format!(
                        "No slideshow image could be applied (crossfade failed: {error})"
                    ));
                } else {
                    self.status("No slideshow image could be applied");
                }
                return false;
            };
            target = next;
        }
    }

    fn apply_fit(&mut self, fit: FitMode) {
        self.finalize_all();
        match self.backend.set_fit(fit) {
            Ok(()) => {
                self.config.shared_fit = fit;
                let restore_result = self.restore_effective_wallpapers();
                self.handoffs.clear();
                let save_result = self.save_config();
                match (restore_result, save_result) {
                    (Ok(()), Ok(())) => self.status("Image fit applied to all monitors"),
                    (Err(error), _) | (Ok(()), Err(error)) => self.status(error),
                }
            }
            Err(error) => self.status(error),
        }
        self.publish();
    }

    fn restore_effective_wallpapers(&self) -> Result<(), String> {
        let wallpapers: Vec<_> = self
            .config
            .monitors
            .iter()
            .filter(|(id, _)| self.registry.is_connected(id))
            .filter_map(|(id, config)| {
                config
                    .current_image
                    .as_ref()
                    .map(|path| (id.clone(), path.clone()))
            })
            .collect();
        let mut first_error = None;
        for (id, path) in wallpapers {
            if let Err(error) = self.backend.set_wallpaper(&id, &path)
                && first_error.is_none()
            {
                first_error = Some(format!(
                    "Image fit was applied, but the wallpaper for {id} could not be restored: {error}"
                ));
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn color_file(&self, rgb: [u8; 3]) -> Result<PathBuf, String> {
        let path = self
            .color_cache
            .join(format!("{:02x}{:02x}{:02x}.bmp", rgb[0], rgb[1], rgb[2]));
        if !path.exists() {
            let image = ImageBuffer::from_pixel(1, 1, Rgb(rgb));
            image
                .save_with_format(&path, ImageFormat::Bmp)
                .map_err(|error| format!("Cannot create color wallpaper: {error}"))?;
        }
        Ok(path)
    }

    fn save_config(&self) -> Result<(), String> {
        self.effects.save(&self.config)
    }

    fn publish(&self) {
        let monitors = self.registry.view(self.config.monitors.keys());
        self.effects.publish(Event::State {
            monitors,
            config: self.config.clone(),
        });
    }

    fn status(&self, message: impl Into<String>) {
        self.effects.publish(Event::Status(message.into()));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        fs,
        path::Path,
        rc::Rc,
        time::SystemTime,
    };

    use super::*;
    use crate::config::SlideshowOrder;

    #[test]
    fn detached_monitor_does_not_hide_connected_monitor() {
        let connected = MonitorInfo {
            id: "connected".into(),
            name: "Connected".into(),
            detail: "1920 × 1080".into(),
            current_wallpaper: None,
            available: true,
        };

        let monitors = collect_monitors(2, |index| match index {
            0 => Ok(Some(connected.clone())),
            1 => Err("GetMonitorRECT failed for detached monitor".into()),
            _ => unreachable!(),
        });

        assert_eq!(monitors, [connected]);
    }

    #[derive(Debug, PartialEq)]
    enum BackendCall {
        Present([u8; 4]),
        SetWallpaper(String, PathBuf),
        SetFit(FitMode),
    }

    #[derive(Default)]
    struct Backend {
        calls: Rc<RefCell<Vec<BackendCall>>>,
        monitors: Vec<MonitorInfo>,
        animations_disabled: bool,
        fail_name: RefCell<Option<String>>,
        fail_overlay: Rc<Cell<bool>>,
        detached: RefCell<HashSet<String>>,
        detach_on_wallpaper: RefCell<Option<PathBuf>>,
    }

    struct TestOverlay {
        calls: Rc<RefCell<Vec<BackendCall>>>,
        fail: Rc<Cell<bool>>,
    }

    impl FadeOverlay for TestOverlay {
        fn present(&mut self, frame: crossfade::Frame<'_>) -> Result<(), String> {
            if self.fail.get() {
                return Err("overlay rejected frame".into());
            }
            let mut pixels = [0; 4];
            frame.draw_bgra(&mut pixels);
            self.calls.borrow_mut().push(BackendCall::Present(pixels));
            Ok(())
        }
    }

    impl WallpaperBackend for Backend {
        type Overlay = TestOverlay;

        fn create_overlay(&self, _: RECT) -> Result<Self::Overlay, String> {
            Ok(TestOverlay {
                calls: Rc::clone(&self.calls),
                fail: Rc::clone(&self.fail_overlay),
            })
        }

        fn canvas(&self, _: &str, fit: FitMode) -> Result<Canvas, String> {
            Ok(Canvas {
                rect: RECT {
                    left: 0,
                    top: 0,
                    right: 2,
                    bottom: 2,
                },
                background: [0; 3],
                fit,
            })
        }

        fn client_area_animations(&self) -> bool {
            !self.animations_disabled
        }

        fn monitor_is_attached(&self, monitor_id: &str) -> Result<bool, String> {
            Ok(self.monitors.iter().any(|monitor| monitor.id == monitor_id)
                && !self.detached.borrow().contains(monitor_id))
        }

        fn monitors(&self) -> Result<Vec<MonitorInfo>, String> {
            Ok(self
                .monitors
                .iter()
                .filter(|monitor| !self.detached.borrow().contains(&monitor.id))
                .cloned()
                .collect())
        }

        fn set_wallpaper(&self, monitor_id: &str, path: &Path) -> Result<(), String> {
            self.calls.borrow_mut().push(BackendCall::SetWallpaper(
                monitor_id.to_owned(),
                path.to_owned(),
            ));
            if self
                .fail_name
                .borrow()
                .as_deref()
                .is_some_and(|name| path.file_name().is_some_and(|file| file == name))
            {
                return Err("wallpaper rejected".into());
            }
            if self.detach_on_wallpaper.borrow().as_deref() == Some(path) {
                self.detached.borrow_mut().insert(monitor_id.to_owned());
            }
            Ok(())
        }

        fn set_fit(&self, fit: FitMode) -> Result<(), String> {
            self.calls.borrow_mut().push(BackendCall::SetFit(fit));
            Ok(())
        }
    }

    struct Effects {
        now: Instant,
        fail_save: bool,
        events: RefCell<Vec<Event>>,
        saved: RefCell<Vec<AppConfig>>,
    }

    impl ControllerEffects for Effects {
        fn now(&self) -> Instant {
            self.now
        }

        fn save(&self, config: &AppConfig) -> Result<(), String> {
            if self.fail_save {
                Err("Cannot save settings: disk full".into())
            } else {
                self.saved.borrow_mut().push(config.clone());
                Ok(())
            }
        }

        fn publish(&self, event: Event) {
            self.events.borrow_mut().push(event);
        }
    }

    struct TestFolder(PathBuf);

    impl TestFolder {
        fn with_images(names: &[&str]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "wallset-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            for name in names {
                fs::write(path.join(name), []).unwrap();
            }
            Self(path)
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn slideshow_controller(
        folder: &Path,
        order: SlideshowOrder,
    ) -> (
        WallpaperController<Backend, Effects>,
        Rc<RefCell<Vec<BackendCall>>>,
    ) {
        let current = folder.join("current.jpg");
        let next = folder.join("next.jpg");
        let calls = Rc::new(RefCell::new(Vec::new()));
        let backend = Backend {
            calls: Rc::clone(&calls),
            monitors: vec![MonitorInfo {
                id: "monitor".into(),
                name: "Monitor".into(),
                detail: String::new(),
                current_wallpaper: Some(current.clone()),
                available: true,
            }],
            ..Backend::default()
        };
        let effects = Effects {
            now: Instant::now(),
            fail_save: false,
            events: RefCell::new(Vec::new()),
            saved: RefCell::new(Vec::new()),
        };
        let mut config = AppConfig::default();
        config.monitors.insert(
            "monitor".into(),
            MonitorConfig {
                mode: WallpaperMode::Slideshow {
                    folder: folder.to_owned(),
                    interval_seconds: 300,
                    order,
                    transition: SlideshowTransition::Disabled,
                },
                current_image: Some(next.clone()),
                remaining_shuffle_deck: vec![current, next],
            },
        );
        (
            WallpaperController::new(backend, effects, PathBuf::new(), config),
            calls,
        )
    }

    #[test]
    fn startup_restore_retains_the_monitors_current_slideshow_image() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let (mut transitions, calls) = slideshow_controller(&folder.0, SlideshowOrder::DateAdded);

        transitions.refresh(true, false).unwrap();

        assert!(calls.borrow().is_empty());
        assert_eq!(
            transitions.config.monitors["monitor"].current_image,
            Some(folder.0.join("current.jpg"))
        );
    }

    #[test]
    fn unchanged_and_same_folder_slideshow_applies_preserve_the_current_image() {
        for order in [SlideshowOrder::DateAdded, SlideshowOrder::Random] {
            let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
            let (mut transitions, calls) = slideshow_controller(&folder.0, order);
            transitions.registry.reconcile(vec![MonitorInfo {
                id: "monitor".into(),
                name: "Monitor".into(),
                detail: String::new(),
                current_wallpaper: Some(folder.0.join("next.jpg")),
                available: true,
            }]);
            let unchanged = transitions.config.monitors["monitor"].mode.clone();

            transitions.handle(Command::Apply {
                monitor_id: "monitor".into(),
                mode: unchanged,
            });
            transitions.handle(Command::Apply {
                monitor_id: "monitor".into(),
                mode: WallpaperMode::Slideshow {
                    folder: folder.0.clone(),
                    interval_seconds: 600,
                    order: match order {
                        SlideshowOrder::DateAdded => SlideshowOrder::Random,
                        SlideshowOrder::Random => SlideshowOrder::DateAdded,
                    },
                    transition: SlideshowTransition::Disabled,
                },
            });

            assert!(calls.borrow().is_empty(), "order: {order:?}");
            let config = &transitions.config.monitors["monitor"];
            assert_eq!(config.current_image, Some(folder.0.join("next.jpg")));
            assert_eq!(
                config.mode,
                WallpaperMode::Slideshow {
                    folder: folder.0.clone(),
                    interval_seconds: 600,
                    order: match order {
                        SlideshowOrder::DateAdded => SlideshowOrder::Random,
                        SlideshowOrder::Random => SlideshowOrder::DateAdded,
                    },
                    transition: SlideshowTransition::Disabled,
                }
            );
        }
    }

    #[test]
    fn applying_a_different_slideshow_folder_starts_that_slideshow() {
        let old_folder = TestFolder::with_images(&["old.jpg"]);
        let new_folder = TestFolder::with_images(&["new.jpg"]);
        let (mut transitions, calls) =
            slideshow_controller(&old_folder.0, SlideshowOrder::DateAdded);
        transitions.registry.reconcile(vec![MonitorInfo {
            id: "monitor".into(),
            name: "Monitor".into(),
            detail: String::new(),
            current_wallpaper: Some(old_folder.0.join("old.jpg")),
            available: true,
        }]);

        transitions.handle(Command::Apply {
            monitor_id: "monitor".into(),
            mode: WallpaperMode::Slideshow {
                folder: new_folder.0.clone(),
                interval_seconds: 300,
                order: SlideshowOrder::DateAdded,
                transition: SlideshowTransition::Disabled,
            },
        });

        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(
            transitions.config.monitors["monitor"].current_image,
            Some(new_folder.0.join("new.jpg"))
        );
    }

    #[test]
    fn reconnect_restore_retains_the_current_image_and_repairs_random_deck() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let (mut transitions, calls) = slideshow_controller(&folder.0, SlideshowOrder::Random);

        transitions.refresh(false, false).unwrap();

        assert!(calls.borrow().is_empty());
        let config = &transitions.config.monitors["monitor"];
        assert_eq!(config.current_image, Some(folder.0.join("current.jpg")));
        assert_eq!(config.remaining_shuffle_deck, [folder.0.join("next.jpg")]);
    }

    #[test]
    fn command_interface_keeps_truthful_state_when_persistence_fails() {
        let effects = Effects {
            now: Instant::now(),
            fail_save: true,
            events: RefCell::new(Vec::new()),
            saved: RefCell::new(Vec::new()),
        };
        let mut transitions = WallpaperController::new(
            Backend::default(),
            effects,
            PathBuf::new(),
            AppConfig::default(),
        );

        assert!(transitions.handle(Command::ApplyFit(FitMode::Tile)));

        assert_eq!(transitions.config.shared_fit, FitMode::Tile);
        let events = transitions.effects.events.borrow();
        assert!(
            events.iter().any(
                |event| matches!(event, Event::Status(message) if message.contains("disk full"))
            )
        );
        assert!(events.iter().any(|event| matches!(event, Event::State { config, .. } if config.shared_fit == FitMode::Tile)));
    }

    #[test]
    fn applying_fit_restores_each_connected_monitors_effective_wallpaper() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let backend = Backend {
            calls: Rc::clone(&calls),
            ..Backend::default()
        };
        let effects = Effects {
            now: Instant::now(),
            fail_save: false,
            events: RefCell::new(Vec::new()),
            saved: RefCell::new(Vec::new()),
        };
        let mut config = AppConfig::default();
        config.monitors.insert(
            "color".into(),
            MonitorConfig {
                mode: WallpaperMode::Color { rgb: [1, 2, 3] },
                current_image: Some("color.bmp".into()),
                remaining_shuffle_deck: Vec::new(),
            },
        );
        config.monitors.insert(
            "slideshow".into(),
            MonitorConfig {
                mode: WallpaperMode::Slideshow {
                    folder: "slides".into(),
                    interval_seconds: 300,
                    order: SlideshowOrder::Random,
                    transition: SlideshowTransition::Disabled,
                },
                current_image: Some("slides/current.jpg".into()),
                remaining_shuffle_deck: vec!["slides/next.jpg".into()],
            },
        );
        config.monitors.insert(
            "disconnected".into(),
            MonitorConfig {
                mode: WallpaperMode::Picture {
                    path: "offline.jpg".into(),
                },
                current_image: Some("offline.jpg".into()),
                remaining_shuffle_deck: Vec::new(),
            },
        );
        let mut transitions = WallpaperController::new(backend, effects, PathBuf::new(), config);
        transitions.registry.reconcile(vec![
            MonitorInfo {
                id: "color".into(),
                name: "Color".into(),
                detail: String::new(),
                current_wallpaper: Some("wrong.jpg".into()),
                available: true,
            },
            MonitorInfo {
                id: "slideshow".into(),
                name: "Slideshow".into(),
                detail: String::new(),
                current_wallpaper: Some("slides/current.jpg".into()),
                available: true,
            },
        ]);
        let config_before = serde_json::to_value(&transitions.config.monitors).unwrap();

        transitions.apply_fit(FitMode::Fit);

        assert_eq!(
            *calls.borrow(),
            [
                BackendCall::SetFit(FitMode::Fit),
                BackendCall::SetWallpaper("color".into(), "color.bmp".into()),
                BackendCall::SetWallpaper("slideshow".into(), "slides/current.jpg".into()),
            ]
        );
        assert_eq!(
            serde_json::to_value(&transitions.config.monitors).unwrap(),
            config_before
        );
    }

    fn crossfade_controller(folder: &Path) -> WallpaperController<Backend, Effects> {
        let (mut controller, _) = slideshow_controller(folder, SlideshowOrder::DateAdded);
        controller.transition_cache = folder.join("transitions");
        let WallpaperMode::Slideshow { transition, .. } =
            &mut controller.config.monitors.get_mut("monitor").unwrap().mode
        else {
            unreachable!();
        };
        *transition = SlideshowTransition::Crossfade { duration_ms: 5000 };
        controller.refresh(true, false).unwrap();
        controller.effects.saved.borrow_mut().clear();
        controller
    }

    fn script_fade(
        controller: &mut WallpaperController<Backend, Effects>,
        id: &str,
        fail_render: bool,
    ) {
        let pending = controller.active.get_mut(id).unwrap();
        let result = if fail_render {
            Err("decode failed".into())
        } else {
            Ok((
                image::RgbImage::from_pixel(1, 1, Rgb([0; 3])),
                image::RgbImage::from_pixel(1, 1, Rgb([255; 3])),
            ))
        };
        pending.fade = Crossfade::scripted(pending.fade.rect, Duration::from_secs(5), result);
    }

    #[test]
    fn timed_crossfades_share_the_loop_and_commit_only_at_the_end() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        let mut second = controller.backend.monitors[0].clone();
        second.id = "second".into();
        controller.backend.monitors.push(second);
        controller.config.monitors.insert(
            "second".into(),
            controller.config.monitors["monitor"].clone(),
        );
        controller.refresh(false, false).unwrap();
        controller.effects.saved.borrow_mut().clear();
        let start = controller.effects.now + Duration::from_secs(300);
        let mut next_poll = start + Duration::from_secs(10);
        controller.effects.now = start;
        controller.tick(&mut next_poll);
        script_fade(&mut controller, "monitor", false);
        script_fade(&mut controller, "second", false);
        controller.tick(&mut next_poll);
        for elapsed in [100, 200, 300] {
            controller.effects.now = start + Duration::from_millis(elapsed);
            controller.tick(&mut next_poll);
        }
        let calls = controller.backend.calls.borrow();
        assert_eq!(calls.len(), 8);
        for (pair, alpha) in calls.as_chunks::<2>().0.iter().zip([0, 5, 10, 15]) {
            assert_eq!(
                pair,
                &[
                    BackendCall::Present([alpha, alpha, alpha, 255]),
                    BackendCall::Present([alpha, alpha, alpha, 255])
                ]
            );
        }
        drop(calls);
        assert_eq!(
            controller.config.monitors["monitor"].current_image,
            Some(folder.0.join("current.jpg"))
        );
        assert!(controller.effects.saved.borrow().is_empty());
        assert!(controller.handle(Command::SetLaunchAtLogin(true)));
        assert_eq!(
            controller.effects.saved.borrow()[0].monitors["second"].current_image,
            Some(folder.0.join("current.jpg"))
        );

        controller.effects.now = start + Duration::from_secs(5);
        controller.tick(&mut next_poll);
        assert!(controller.active.is_empty());
        assert_eq!(controller.handoffs.len(), 2);
        controller.advance_crossfades(controller.effects.now + crossfade::HANDOFF_TIME);
        assert!(controller.handoffs.is_empty());
        let saved = controller.effects.saved.borrow();
        for id in ["monitor", "second"] {
            assert_eq!(
                saved.last().unwrap().monitors[id].current_image,
                Some(folder.0.join("next.jpg"))
            );
            assert!(
                controller
                    .backend
                    .calls
                    .borrow()
                    .contains(&BackendCall::SetWallpaper(
                        id.into(),
                        folder.0.join("next.jpg")
                    ))
            );
        }
        assert!(
            controller
                .slideshows
                .due(start + Duration::from_secs(299))
                .is_empty()
        );
        assert_eq!(
            controller.slideshows.due(start + Duration::from_secs(300)),
            ["monitor", "second"]
        );
    }

    #[test]
    fn renderer_and_intermediate_failures_warn_and_install_the_original() {
        for fail_frame in [false, true] {
            let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
            let mut controller = crossfade_controller(&folder.0);
            controller.handle(Command::Next("monitor".into()));
            script_fade(&mut controller, "monitor", !fail_frame);
            let now = controller.effects.now;
            if fail_frame {
                controller.advance_crossfades(now);
                controller.backend.fail_overlay.set(true);
            }
            controller.advance_crossfades(now + crossfade::FRAME_INTERVAL);
            assert!(controller.active.is_empty());
            assert_eq!(
                controller.backend.calls.borrow().last(),
                Some(&BackendCall::SetWallpaper(
                    "monitor".into(),
                    folder.0.join("next.jpg")
                ))
            );
            assert_eq!(
                controller.effects.saved.borrow().last().unwrap().monitors["monitor"].current_image,
                Some(folder.0.join("next.jpg"))
            );
            assert!(controller.effects.events.borrow().iter().any(|event| matches!(event, Event::Status(text) if text.starts_with("Crossfade skipped:"))));
            assert!(controller.handoffs.is_empty());
        }
    }

    #[test]
    fn a_failed_original_retries_remaining_candidates() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        controller.handle(Command::Next("monitor".into()));
        let target = controller.active["monitor"].target.clone();
        assert_eq!(target, folder.0.join("next.jpg"));
        *controller.backend.fail_name.borrow_mut() = Some("next.jpg".into());

        assert!(!controller.handle(Command::Stop));
        assert_eq!(
            *controller.backend.calls.borrow(),
            [
                BackendCall::SetWallpaper("monitor".into(), target),
                BackendCall::SetWallpaper("monitor".into(), folder.0.join("current.jpg")),
            ]
        );
        assert_eq!(
            controller.effects.saved.borrow().last().unwrap().monitors["monitor"].current_image,
            Some(folder.0.join("current.jpg"))
        );
    }

    #[test]
    fn windows_animation_preference_skips_the_crossfade() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        controller.backend.animations_disabled = true;
        controller.handle(Command::Next("monitor".into()));
        assert!(controller.active.is_empty());
        assert_eq!(
            *controller.backend.calls.borrow(),
            [BackendCall::SetWallpaper(
                "monitor".into(),
                folder.0.join("next.jpg")
            ),]
        );
    }

    #[test]
    fn next_fit_and_stop_finalize_the_pending_target() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        controller.handle(Command::Next("monitor".into()));
        controller.handle(Command::NextAll);
        assert_eq!(
            controller.config.monitors["monitor"].current_image,
            Some(folder.0.join("next.jpg"))
        );
        assert_eq!(
            controller.active["monitor"].target,
            folder.0.join("current.jpg")
        );

        controller.handle(Command::ApplyFit(FitMode::Fit));
        assert!(controller.active.is_empty());
        let calls = controller.backend.calls.borrow();
        assert_eq!(
            calls[1],
            BackendCall::SetWallpaper("monitor".into(), folder.0.join("current.jpg"))
        );
        assert_eq!(calls[2], BackendCall::SetFit(FitMode::Fit));
        drop(calls);

        controller.handle(Command::Next("monitor".into()));
        assert!(!controller.handle(Command::Stop));
        assert!(controller.active.is_empty());
        assert_eq!(
            controller.effects.saved.borrow().last().unwrap().monitors["monitor"].current_image,
            Some(folder.0.join("next.jpg"))
        );
    }

    #[test]
    fn applying_a_mode_cancels_the_pending_target() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg", "picture.bmp"]);
        let mut controller = crossfade_controller(&folder.0);
        controller.handle(Command::Next("monitor".into()));
        let picture = folder.0.join("picture.bmp");
        controller.handle(Command::Apply {
            monitor_id: "monitor".into(),
            mode: WallpaperMode::Picture {
                path: picture.clone(),
            },
        });
        assert!(controller.active.is_empty());
        assert_eq!(
            *controller.backend.calls.borrow(),
            [BackendCall::SetWallpaper("monitor".into(), picture)]
        );
    }

    #[test]
    fn detaching_between_polls_cancels_the_active_fade_before_installing() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        let id = "monitor";
        controller.handle(Command::Next(id.into()));
        script_fade(&mut controller, id, false);
        let started = controller.effects.now;
        controller.advance_crossfades(started);
        assert!(controller.active[id].overlay.is_some());

        controller.backend.detached.borrow_mut().insert(id.into());
        controller.advance_crossfades(started + Duration::from_secs(5));
        assert!(controller.active.is_empty());
        assert!(!controller.registry.is_connected(id));
        assert!(controller.effects.saved.borrow().is_empty());
        assert_eq!(
            controller.config.monitors[id].current_image,
            Some(folder.0.join("current.jpg"))
        );
        assert!(
            !controller
                .backend
                .calls
                .borrow()
                .iter()
                .any(|call| matches!(call, BackendCall::SetWallpaper(..)))
        );
    }

    #[test]
    fn detaching_during_native_install_keeps_the_committed_image_for_reconnect() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        let id = "monitor";
        let current = folder.0.join("current.jpg");
        let target = folder.0.join("next.jpg");

        controller.handle(Command::Next(id.into()));
        *controller.backend.detach_on_wallpaper.borrow_mut() = Some(target.clone());
        controller.handle(Command::Stop);
        assert!(!controller.registry.is_connected(id));
        assert_eq!(
            controller.config.monitors[id].current_image,
            Some(current.clone())
        );
        assert!(controller.effects.saved.borrow().is_empty());
        assert_eq!(
            *controller.backend.calls.borrow(),
            [BackendCall::SetWallpaper(id.into(), target.clone())]
        );

        // Windows might have retained the uncommitted assignment for this monitor.
        controller.backend.monitors[0].current_wallpaper = Some(target);
        controller.backend.detached.borrow_mut().clear();
        controller.refresh(false, false).unwrap();
        assert_eq!(
            controller.backend.calls.borrow().last(),
            Some(&BackendCall::SetWallpaper(id.into(), current.clone()))
        );
        assert_eq!(controller.config.monitors[id].current_image, Some(current));
        assert!(controller.active.is_empty());
    }

    #[test]
    fn disconnect_discards_the_fade_and_reconnect_restores_the_committed_image() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        controller.handle(Command::Next("monitor".into()));
        let mut monitors = std::mem::take(&mut controller.backend.monitors);
        controller.refresh(false, false).unwrap();
        assert!(controller.active.is_empty());
        assert!(controller.effects.saved.borrow().is_empty());

        monitors[0].current_wallpaper = Some(folder.0.join("next.jpg"));
        controller.backend.monitors = monitors;
        controller.refresh(false, false).unwrap();
        assert_eq!(
            *controller.backend.calls.borrow(),
            [BackendCall::SetWallpaper(
                "monitor".into(),
                folder.0.join("current.jpg")
            ),]
        );
        assert_eq!(
            controller.config.monitors["monitor"].current_image,
            Some(folder.0.join("current.jpg"))
        );
    }

    #[test]
    fn stale_frames_are_cleared_after_startup_restoration() {
        let folder = TestFolder::with_images(&["current.jpg", "next.jpg"]);
        let mut controller = crossfade_controller(&folder.0);
        fs::create_dir(&controller.transition_cache).unwrap();
        let stale = controller.transition_cache.join("frame-99-a.jpg");
        fs::write(&stale, []).unwrap();
        controller.backend.monitors[0].current_wallpaper = Some(stale.clone());
        let calls = Rc::clone(&controller.backend.calls);
        let (tx, rx) = mpsc::channel();
        tx.send(Command::Stop).unwrap();
        controller.run(rx);
        assert_eq!(
            *calls.borrow(),
            [BackendCall::SetWallpaper(
                "monitor".into(),
                folder.0.join("current.jpg")
            )]
        );
        assert!(!stale.exists());
    }

    struct LiveWallpaperRestore {
        backend: WindowsWallpaper,
        position: DESKTOP_WALLPAPER_POSITION,
        original: Vec<(String, PathBuf)>,
    }

    impl LiveWallpaperRestore {
        fn capture() -> Self {
            let backend = WindowsWallpaper::new().unwrap();
            let original = backend
                .monitors()
                .unwrap()
                .into_iter()
                .map(|monitor| {
                    let path = monitor
                        .current_wallpaper
                        .filter(|path| path.is_file())
                        .expect("Each connected monitor must have a restorable wallpaper file");
                    (monitor.id, path)
                })
                .collect();
            Self {
                position: unsafe { backend.api.GetPosition() }.unwrap(),
                backend,
                original,
            }
        }

        fn apply(&self) -> Result<(), String> {
            unsafe { self.backend.api.SetPosition(self.position) }
                .map_err(|error| error.to_string())?;
            for (id, path) in &self.original {
                self.backend.set_wallpaper(id, path)?;
            }
            Ok(())
        }
    }

    impl Drop for LiveWallpaperRestore {
        fn drop(&mut self) {
            if let Err(error) = self.apply() {
                eprintln!("Could not restore the original desktop: {error}");
            }
        }
    }

    #[test]
    #[ignore = "temporarily changes the live Windows desktop on two connected monitors"]
    fn live_crossfade_on_two_monitors_for_each_fit_mode() {
        let folder = TestFolder::with_images(&[]);
        let restore = LiveWallpaperRestore::capture();
        let monitors = restore.backend.monitors().unwrap();
        assert!(monitors.len() >= 2, "Connect at least two monitors");
        println!(
            "Windows client-area animations enabled: {}",
            restore.backend.client_area_animations()
        );

        let current = folder.0.join("from.png");
        let target = folder.0.join("to.png");
        image::RgbImage::from_fn(640, 360, |x, y| {
            Rgb([200, (x % 256) as u8, (y % 256) as u8])
        })
        .save(&current)
        .unwrap();
        image::RgbImage::from_fn(360, 640, |x, y| {
            Rgb([(y % 256) as u8, 200, (x % 256) as u8])
        })
        .save(&target)
        .unwrap();
        for fit in [
            FitMode::Fill,
            FitMode::Fit,
            FitMode::Stretch,
            FitMode::Center,
            FitMode::Tile,
        ] {
            restore.backend.set_fit(fit).unwrap();
            let mut active: Vec<_> = monitors
                .iter()
                .take(2)
                .map(|monitor| {
                    restore
                        .backend
                        .set_wallpaper(&monitor.id, &current)
                        .unwrap();
                    let canvas = restore.backend.canvas(&monitor.id, fit).unwrap();
                    let fade = Crossfade::start(
                        current.clone(),
                        target.clone(),
                        canvas,
                        Duration::from_secs(5),
                    )
                    .unwrap();
                    let overlay = restore.backend.create_overlay(canvas.rect).unwrap();
                    (monitor.id.as_str(), Some(fade), overlay, 0)
                })
                .collect();
            let start = Instant::now();
            while active.iter().any(|(_, fade, _, _)| fade.is_some()) {
                desktop_overlay::dispatch_messages();
                for (id, fade, overlay, frame_count) in &mut active {
                    let Some(crossfade) = fade.as_mut() else {
                        continue;
                    };
                    match crossfade.advance(Instant::now()).unwrap() {
                        Update::Waiting => {}
                        Update::Frame(frame) => {
                            overlay.present(frame).unwrap();
                            *frame_count += 1;
                        }
                        Update::Finished => {
                            overlay.present(crossfade.final_frame().unwrap()).unwrap();
                            restore.backend.set_wallpaper(id, &target).unwrap();
                            let installed = restore
                                .backend
                                .monitors()
                                .unwrap()
                                .into_iter()
                                .find(|monitor| monitor.id == *id)
                                .unwrap()
                                .current_wallpaper
                                .unwrap();
                            assert!(crate::slideshow::windows_paths_equal(&installed, &target));
                            *fade = None;
                        }
                    }
                }
                assert!(
                    start.elapsed() < Duration::from_secs(30),
                    "Crossfade timed out for {fit:?}"
                );
                thread::sleep(crossfade::POLL_INTERVAL);
            }
            let finished = Instant::now();
            while finished.elapsed() < crossfade::HANDOFF_TIME {
                desktop_overlay::dispatch_messages();
                thread::sleep(crossfade::POLL_INTERVAL);
            }
            assert!(active.iter().all(|(_, _, _, count)| *count >= 2));
            println!(
                "{fit:?}: {} and {} intermediate frames in {:.2?}",
                active[0].3,
                active[1].3,
                start.elapsed()
            );
        }
        restore.apply().unwrap();
    }

    #[test]
    #[ignore = "requires an unobstructed Windows desktop and temporarily changes wallpaper"]
    fn live_crossfade_presents_intermediate_colors() {
        use desktop_overlay::desktop_pixel;

        const BEFORE: [u8; 3] = [240, 32, 24];
        const AFTER: [u8; 3] = [24, 32, 240];
        let near = |observed: [u8; 3], expected: [u8; 3]| {
            observed
                .into_iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 12)
        };
        let folder = TestFolder::with_images(&[]);
        let restore = LiveWallpaperRestore::capture();
        let backend = &restore.backend;
        assert!(
            backend.client_area_animations(),
            "Enable Windows animation effects for this test"
        );
        backend.set_fit(FitMode::Stretch).unwrap();

        let current = folder.0.join("current.png");
        let target = folder.0.join("target.png");
        image::RgbImage::from_pixel(64, 64, Rgb(BEFORE))
            .save(&current)
            .unwrap();
        image::RgbImage::from_pixel(64, 64, Rgb(AFTER))
            .save(&target)
            .unwrap();
        let monitors = backend.monitors().unwrap();
        for monitor in &monitors {
            backend.set_wallpaper(&monitor.id, &current).unwrap();
        }

        let baseline = Instant::now();
        let (id, x, y) = loop {
            let visible = monitors.iter().find_map(|monitor| {
                let rect = backend.canvas(&monitor.id, FitMode::Stretch).unwrap().rect;
                for column in 1..6 {
                    for row in 1..6 {
                        let x = rect.left + (rect.right - rect.left) * column / 6;
                        let y = rect.top + (rect.bottom - rect.top) * row / 6;
                        if near(desktop_pixel(x, y), BEFORE) {
                            return Some((monitor.id.as_str(), x, y));
                        }
                    }
                }
                None
            });
            if let Some(visible) = visible {
                break visible;
            }
            assert!(
                baseline.elapsed() < Duration::from_secs(8),
                "Could not see the synthetic starting wallpaper. Leave a desktop unobstructed."
            );
            thread::sleep(Duration::from_millis(100));
        };

        for duration_ms in [200, 1_000, 3_000, 5_000] {
            backend.set_wallpaper(id, &current).unwrap();
            let baseline = Instant::now();
            while !near(desktop_pixel(x, y), BEFORE) {
                assert!(
                    baseline.elapsed() < Duration::from_secs(3),
                    "Could not see the starting wallpaper"
                );
                thread::sleep(crossfade::POLL_INTERVAL);
            }

            let start = Instant::now();
            let mut config = AppConfig {
                shared_fit: FitMode::Stretch,
                ..AppConfig::default()
            };
            config.monitors.insert(
                id.into(),
                MonitorConfig {
                    mode: WallpaperMode::Slideshow {
                        folder: folder.0.clone(),
                        interval_seconds: 300,
                        order: SlideshowOrder::DateAdded,
                        transition: SlideshowTransition::Crossfade { duration_ms },
                    },
                    current_image: Some(current.clone()),
                    remaining_shuffle_deck: Vec::new(),
                },
            );
            let effects = Effects {
                now: start,
                fail_save: false,
                events: RefCell::new(Vec::new()),
                saved: RefCell::new(Vec::new()),
            };
            let mut controller = WallpaperController::new(
                WindowsWallpaper::new().unwrap(),
                effects,
                PathBuf::new(),
                config,
            );
            controller.registry.reconcile(backend.monitors().unwrap());
            assert!(controller.handle(Command::Next(id.into())));
            assert!(controller.active.contains_key(id));
            let mut visible_blends = 0;
            let mut target_visible = false;
            while !controller.active.is_empty() || !controller.handoffs.is_empty() {
                desktop_overlay::dispatch_messages();
                controller.effects.now = Instant::now();
                controller.advance_crossfades(controller.effects.now);
                let rgb @ [red, green, blue] = desktop_pixel(x, y);
                if let Some(overlay) = controller
                    .active
                    .get(id)
                    .and_then(|pending| pending.overlay.as_ref())
                {
                    assert!(!overlay.accepts_input_at(x, y));
                    if !near(rgb, BEFORE)
                        && !near(rgb, AFTER)
                        && green.abs_diff(32) <= 12
                        && (u16::from(red) + u16::from(blue)).abs_diff(264) <= 24
                    {
                        visible_blends += 1;
                    }
                }
                if controller.active.is_empty() {
                    if near(rgb, AFTER) {
                        target_visible = true;
                    } else {
                        assert!(
                            !target_visible && !near(rgb, BEFORE),
                            "Wallpaper flashed at handoff for {duration_ms} ms: {rgb:?}"
                        );
                    }
                }
                assert!(
                    start.elapsed() < Duration::from_secs(15),
                    "Crossfade timed out"
                );
                thread::sleep(crossfade::POLL_INTERVAL);
            }
            assert!(target_visible, "Could not see the final wallpaper");
            assert!(
                visible_blends >= 2,
                "{duration_ms} ms: only {visible_blends} sampled pixels showed a blend"
            );
            assert_eq!(
                controller.effects.saved.borrow().last().unwrap().monitors[id].current_image,
                Some(target.clone())
            );
            let installed = backend
                .monitors()
                .unwrap()
                .into_iter()
                .find(|monitor| monitor.id == id)
                .unwrap()
                .current_wallpaper
                .unwrap();
            assert!(crate::slideshow::windows_paths_equal(&installed, &target));
            println!(
                "{duration_ms} ms: {visible_blends} visible blend samples and a clean handoff"
            );
        }
    }

    #[test]
    fn stop_command_ends_the_transition_loop() {
        let effects = Effects {
            now: Instant::now(),
            fail_save: false,
            events: RefCell::new(Vec::new()),
            saved: RefCell::new(Vec::new()),
        };
        let mut transitions = WallpaperController::new(
            Backend::default(),
            effects,
            PathBuf::new(),
            AppConfig::default(),
        );
        assert!(!transitions.handle(Command::Stop));
    }
}
