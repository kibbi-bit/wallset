use std::{
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
};

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, VecModel};
use windows::Win32::Foundation::RECT;

use crate::{
    AboutWindow, AppTray, AppWindow, MonitorRow, WallpaperKind,
    config::{AppConfig, FitMode, Paths, SlideshowOrder, WallpaperMode},
    instance::InstanceGuard,
    startup,
    wallpaper::{self, Command, Event, MonitorInfo},
    wallpaper_draft::{IntervalUnit, WallpaperDraft},
};

#[derive(Default)]
struct UiState {
    monitors: Vec<MonitorInfo>,
    config: AppConfig,
    selected_id: Option<String>,
}

impl UiState {
    fn selected_draft(&self) -> WallpaperDraft {
        let Some(id) = &self.selected_id else {
            return WallpaperDraft::Current { path: None };
        };
        if let Some(config) = self.config.monitors.get(id) {
            return WallpaperDraft::from_mode(&config.mode);
        }
        let path = self
            .monitors
            .iter()
            .find(|monitor| &monitor.id == id)
            .and_then(|monitor| monitor.current_wallpaper.clone());
        WallpaperDraft::Current { path }
    }

    fn accept_state(
        &mut self,
        monitors: Vec<MonitorInfo>,
        config: AppConfig,
    ) -> Option<WallpaperDraft> {
        let previous_draft = self.selected_draft();
        let selection = self
            .selected_id
            .as_ref()
            .filter(|id| monitors.iter().any(|monitor| &monitor.id == *id))
            .cloned()
            .or_else(|| monitors.first().map(|monitor| monitor.id.clone()));
        let selection_changed = selection != self.selected_id;
        self.selected_id = selection;
        self.monitors = monitors;
        self.config = config;

        let draft = self.selected_draft();
        (selection_changed || previous_draft != draft).then_some(draft)
    }
}

pub fn run(instance: InstanceGuard) -> Result<(), Box<dyn std::error::Error>> {
    let paths = Paths::discover()?;
    let mut config = AppConfig::load(&paths.config_file).unwrap_or_else(|error| {
        eprintln!("Could not load Wallset configuration: {error}");
        AppConfig::default()
    });
    config.launch_at_login = startup::is_enabled();

    let window = AppWindow::new()?;
    if let Ok(height) = available_client_height() {
        window.set_available_height(height);
    }
    let about = AboutWindow::new()?;
    let tray = AppTray::new()?;
    about.set_wallset_version(env!("CARGO_PKG_VERSION").into());
    window.set_fit_index(config.shared_fit.index());
    window.set_launch_at_login(config.launch_at_login);

    let state = Arc::new(Mutex::new(UiState {
        config: config.clone(),
        ..UiState::default()
    }));
    let (event_tx, event_rx) = mpsc::channel();
    let (command_tx, wallpaper_worker) = wallpaper::spawn(paths, config, event_tx);

    wire_window(&window, Arc::clone(&state), command_tx.clone());
    wire_about(&window, &about, &tray);
    wire_tray(&window, &tray, command_tx.clone());
    forward_events(&window, Arc::clone(&state), event_rx);
    watch_activation(&window, instance.activation_event());

    window
        .window()
        .on_close_requested(|| CloseRequestResponse::HideWindow);
    let ui_result = (|| {
        tray.show()?;
        if !std::env::args().any(|argument| argument == "--background") {
            window.show()?;
        }
        slint::run_event_loop()
    })();
    let _ = command_tx.send(Command::Stop);
    wallpaper_worker
        .join()
        .map_err(|_| "The wallpaper controller stopped unexpectedly")?;
    drop(instance);
    ui_result?;
    Ok(())
}

fn wire_about(window: &AppWindow, about: &AboutWindow, tray: &AppTray) {
    about
        .window()
        .on_close_requested(|| CloseRequestResponse::HideWindow);

    let weak = about.as_weak();
    window.on_about(move || {
        if let Some(about) = weak.upgrade() {
            let _ = about.show();
        }
    });

    let weak = about.as_weak();
    tray.on_about(move || {
        if let Some(about) = weak.upgrade() {
            let _ = about.show();
        }
    });

    let weak = about.as_weak();
    about.on_dismiss(move || {
        if let Some(about) = weak.upgrade() {
            let _ = about.hide();
        }
    });
}

// Before the first show there is no native window to measure. Use the primary
// work area for the initial preference, then let Slint follow actual resizes.
fn available_client_height() -> windows::core::Result<f32> {
    use windows::Win32::UI::{
        HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem},
        WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW, WS_OVERLAPPEDWINDOW},
    };

    let mut work = RECT::default();
    let mut frame = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes one RECT. Both output rectangles are
    // exclusively borrowed for the synchronous calls and contain no pointers.
    let dpi = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            Default::default(),
        )?;
        let dpi = GetDpiForSystem();
        AdjustWindowRectExForDpi(
            &mut frame,
            WS_OVERLAPPEDWINDOW,
            false,
            Default::default(),
            dpi,
        )?;
        dpi
    };
    Ok(logical_client_height(work, frame, dpi))
}

fn logical_client_height(work: RECT, frame: RECT, dpi: u32) -> f32 {
    let pixels = (work.bottom - work.top) - (frame.bottom - frame.top);
    // Round down so the scaled window frame fits entirely within the work area.
    (pixels as f32 * 96.0 / dpi as f32).floor()
}

fn watch_activation(window: &AppWindow, event: windows::Win32::Foundation::HANDLE) {
    use windows::Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::{INFINITE, WaitForSingleObject},
    };
    let weak = window.as_weak();
    let event_value = event.0 as usize;
    std::thread::spawn(move || {
        loop {
            let event = HANDLE(event_value as *mut _);
            if unsafe { WaitForSingleObject(event, INFINITE) } != WAIT_OBJECT_0 {
                break;
            }
            if weak
                .upgrade_in_event_loop(|window| {
                    let _ = window.show();
                })
                .is_err()
            {
                break;
            }
        }
    });
}

fn wire_window(window: &AppWindow, state: Arc<Mutex<UiState>>, command_tx: mpsc::Sender<Command>) {
    let weak = window.as_weak();
    let state_for_select = Arc::clone(&state);
    window.on_select_monitor(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut state = state_for_select.lock().expect("UI state poisoned");
        let Some(monitor) = state.monitors.get(index as usize) else {
            return;
        };
        state.selected_id = Some(monitor.id.clone());
        window.set_selected_index(index);
        load_selected_draft(&window, &state);
    });

    let weak = window.as_weak();
    let state_for_picture = Arc::clone(&state);
    window.on_choose_picture(move || {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Choose wallpaper")
            .add_filter("Wallpaper images", &["jpg", "jpeg", "png", "bmp"])
            .pick_file()
            && let Some(window) = weak.upgrade()
        {
            window.set_draft_picture_path(path.to_string_lossy().into_owned().into());
            set_preview_path(&window, &path);
            update_can_apply(
                &window,
                &state_for_picture.lock().expect("UI state poisoned"),
            );
        }
    });

    let weak = window.as_weak();
    let state_for_folder = Arc::clone(&state);
    window.on_choose_folder(move || {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Choose slideshow folder")
            .pick_folder()
            && let Some(window) = weak.upgrade()
        {
            window.set_draft_slideshow_folder(path.to_string_lossy().into_owned().into());
            update_can_apply(
                &window,
                &state_for_folder.lock().expect("UI state poisoned"),
            );
        }
    });

    let weak = window.as_weak();
    let state_for_draft = Arc::clone(&state);
    window.on_draft_changed(move || {
        if let Some(window) = weak.upgrade() {
            update_can_apply(&window, &state_for_draft.lock().expect("UI state poisoned"));
        }
    });

    let weak = window.as_weak();
    window.on_color_edited(move |value| {
        if let Some(rgb) = (WallpaperDraft::Color {
            value: value.to_string(),
        })
        .color_rgb()
            && let Some(window) = weak.upgrade()
        {
            window.set_preview_color(slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]));
        }
    });

    let weak = window.as_weak();
    let state_for_apply = Arc::clone(&state);
    let tx = command_tx.clone();
    window.on_apply_monitor(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = state_for_apply.lock().expect("UI state poisoned");
        let Some(monitor_id) = state.selected_id.clone() else {
            window.set_status_text("Select a monitor first".into());
            return;
        };
        match mode_from_draft(&window) {
            Ok(mode) if state.config.monitors.get(&monitor_id).map(|c| &c.mode) != Some(&mode) => {
                let _ = tx.send(Command::Apply { monitor_id, mode });
            }
            Ok(_) => window.set_can_apply(false),
            Err(error) => window.set_status_text(error.into()),
        }
    });

    let weak = window.as_weak();
    let tx = command_tx.clone();
    window.on_apply_fit(move || {
        if let Some(window) = weak.upgrade() {
            let _ = tx.send(Command::ApplyFit(FitMode::from_index(
                window.get_fit_index(),
            )));
        }
    });

    let tx = command_tx.clone();
    window.on_refresh_monitors(move || {
        let _ = tx.send(Command::Refresh);
    });

    let state_for_next = Arc::clone(&state);
    let tx = command_tx.clone();
    window.on_next_wallpaper(move || {
        if let Some(id) = state_for_next
            .lock()
            .expect("UI state poisoned")
            .selected_id
            .clone()
        {
            let _ = tx.send(Command::Next(id));
        }
    });

    let weak = window.as_weak();
    let tx = command_tx;
    window.on_startup_changed(move |enabled| match startup::set_enabled(enabled) {
        Ok(()) => {
            let _ = tx.send(Command::SetLaunchAtLogin(enabled));
        }
        Err(error) => {
            if let Some(window) = weak.upgrade() {
                window.set_launch_at_login(!enabled);
                window.set_status_text(format!("Could not update startup setting: {error}").into());
            }
        }
    });
}

fn wire_tray(window: &AppWindow, tray: &AppTray, command_tx: mpsc::Sender<Command>) {
    let weak = window.as_weak();
    tray.on_open(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.show();
        }
    });
    let weak = window.as_weak();
    tray.on_icon_clicked(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.show();
        }
    });

    let tx = command_tx.clone();
    tray.on_next_all(move || {
        let _ = tx.send(Command::NextAll);
    });

    let tray_weak = tray.as_weak();
    tray.on_quit(move || {
        if let Some(tray) = tray_weak.upgrade() {
            let _ = tray.hide();
        }
        let _ = slint::quit_event_loop();
    });
}

fn forward_events(window: &AppWindow, state: Arc<Mutex<UiState>>, event_rx: mpsc::Receiver<Event>) {
    let weak = window.as_weak();
    std::thread::spawn(move || {
        while let Ok(event) = event_rx.recv() {
            let state = Arc::clone(&state);
            let weak = weak.clone();
            let _ = weak.upgrade_in_event_loop(move |window| match event {
                Event::State { monitors, config } => {
                    let mut state = state.lock().expect("UI state poisoned");
                    let draft = state.accept_state(monitors, config);
                    update_monitor_model(&window, &state);
                    if let Some(draft) = draft {
                        render_draft(&window, &draft);
                    }
                    update_can_apply(&window, &state);
                    window.set_fit_index(state.config.shared_fit.index());
                    window.set_launch_at_login(state.config.launch_at_login);
                }
                Event::Status(message) => window.set_status_text(message.into()),
                Event::Busy(busy) => window.set_busy(busy),
            });
        }
    });
}

fn update_monitor_model(window: &AppWindow, state: &UiState) {
    let rows: Vec<MonitorRow> = state
        .monitors
        .iter()
        .map(|monitor| MonitorRow {
            id: monitor.id.clone().into(),
            name: monitor.name.clone().into(),
            detail: monitor.detail.clone().into(),
            managed: state.config.monitors.contains_key(&monitor.id),
            available: monitor.available,
        })
        .collect();
    window.set_monitors(ModelRc::new(VecModel::from(rows)));
    let selected = state
        .selected_id
        .as_ref()
        .and_then(|id| state.monitors.iter().position(|monitor| &monitor.id == id))
        .unwrap_or(0);
    window.set_selected_index(selected as i32);
}

fn load_selected_draft(window: &AppWindow, state: &UiState) {
    render_draft(window, &state.selected_draft());
    update_can_apply(window, state);
}

fn update_can_apply(window: &AppWindow, state: &UiState) {
    let saved = state
        .selected_id
        .as_ref()
        .and_then(|id| state.config.monitors.get(id))
        .map(|config| &config.mode);
    let can_apply =
        draft_from_window(window).is_applyable_against(saved) && state.selected_id.is_some();
    window.set_can_apply(can_apply);
}

fn render_draft(window: &AppWindow, draft: &WallpaperDraft) {
    if !matches!(draft, WallpaperDraft::Slideshow { .. }) {
        window.set_draft_slideshow_order(0);
        window.set_draft_crossfade(false);
        window.set_draft_crossfade_seconds("1.0".into());
    }

    match draft {
        WallpaperDraft::Current { path } => {
            window.set_draft_kind(WallpaperKind::Current);
            window.set_current_path(
                path.as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .into(),
            );
            if let Some(path) = path {
                set_preview_path(window, path);
            } else {
                window.set_preview_image(slint::Image::default());
            }
        }
        WallpaperDraft::Picture { path } => {
            window.set_draft_kind(WallpaperKind::Picture);
            window.set_draft_picture_path(path.to_string_lossy().into_owned().into());
            set_preview_path(window, path);
        }
        WallpaperDraft::Color { value } => {
            window.set_draft_kind(WallpaperKind::Color);
            window.set_draft_color(value.clone().into());
            if let Some(rgb) = draft.color_rgb() {
                window.set_preview_color(slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]));
            }
        }
        WallpaperDraft::Slideshow {
            folder,
            interval_value,
            interval_unit,
            order,
            crossfade,
            crossfade_seconds,
        } => {
            window.set_draft_kind(WallpaperKind::Slideshow);
            window.set_draft_slideshow_folder(folder.to_string_lossy().into_owned().into());
            window.set_draft_interval_value(interval_value.clone().into());
            window.set_draft_interval_unit(match interval_unit {
                IntervalUnit::Minutes => 0,
                IntervalUnit::Hours => 1,
            });
            window.set_draft_crossfade(*crossfade);
            window.set_draft_crossfade_seconds(crossfade_seconds.clone().into());
            window.set_draft_slideshow_order(match order {
                SlideshowOrder::DateAdded => 0,
                SlideshowOrder::Random => 1,
            });
        }
    }
}

fn set_preview_path(window: &AppWindow, path: &std::path::Path) {
    window.set_preview_image(slint::Image::load_from_path(path).unwrap_or_default());
}

fn mode_from_draft(window: &AppWindow) -> Result<WallpaperMode, String> {
    draft_from_window(window).apply_intent()
}

fn draft_from_window(window: &AppWindow) -> WallpaperDraft {
    match window.get_draft_kind() {
        WallpaperKind::Picture => WallpaperDraft::Picture {
            path: PathBuf::from(window.get_draft_picture_path().as_str()),
        },
        WallpaperKind::Color => WallpaperDraft::Color {
            value: window.get_draft_color().to_string(),
        },
        WallpaperKind::Slideshow => WallpaperDraft::Slideshow {
            folder: PathBuf::from(window.get_draft_slideshow_folder().as_str()),
            interval_value: window.get_draft_interval_value().to_string(),
            interval_unit: if window.get_draft_interval_unit() == 1 {
                IntervalUnit::Hours
            } else {
                IntervalUnit::Minutes
            },
            crossfade: window.get_draft_crossfade(),
            crossfade_seconds: window.get_draft_crossfade_seconds().to_string(),
            order: if window.get_draft_slideshow_order() == 1 {
                SlideshowOrder::Random
            } else {
                SlideshowOrder::DateAdded
            },
        },
        WallpaperKind::Current => WallpaperDraft::Current { path: None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MonitorConfig, SlideshowTransition};

    #[test]
    fn client_height_excludes_the_scaled_frame_and_rounds_down() {
        // Simulate a 1080px display with a top taskbar at 100%, 125% and 150%.
        // At 125% and 150% the client heights are 776.8 and 632.67 logical pixels.
        for (dpi, taskbar, frame_top, frame_bottom, expected) in [
            (96, 48, -31, 8, 993.),
            (120, 60, -39, 10, 776.),
            (144, 72, -47, 12, 632.),
        ] {
            let work = RECT {
                top: taskbar,
                bottom: 1080,
                ..Default::default()
            };
            let frame = RECT {
                top: frame_top,
                bottom: frame_bottom,
                ..Default::default()
            };
            assert_eq!(
                logical_client_height(work, frame, dpi),
                expected,
                "{dpi} DPI"
            );
        }
    }

    #[test]
    fn slideshow_advances_keep_the_current_wallpaper_draft() {
        let mode = WallpaperMode::Slideshow {
            folder: "photos".into(),
            interval_seconds: 300,
            order: SlideshowOrder::DateAdded,
            transition: SlideshowTransition::Disabled,
        };
        let mut config = AppConfig::default();
        for id in ["one", "two"] {
            config.monitors.insert(
                id.into(),
                MonitorConfig {
                    mode: mode.clone(),
                    current_image: Some("first.jpg".into()),
                    remaining_shuffle_deck: Vec::new(),
                },
            );
        }
        let mut monitors = ["one", "two"]
            .into_iter()
            .map(|id| MonitorInfo {
                id: id.into(),
                name: id.into(),
                detail: String::new(),
                current_wallpaper: Some("first.jpg".into()),
                available: true,
            })
            .collect::<Vec<_>>();
        let mut state = UiState::default();
        assert!(
            state
                .accept_state(monitors.clone(), config.clone())
                .is_some()
        );

        for index in [1, 0] {
            let monitor = &mut monitors[index];
            monitor.current_wallpaper = Some("next.jpg".into());
            let saved = config.monitors.get_mut(&monitor.id).unwrap();
            saved.current_image = monitor.current_wallpaper.clone();
            saved.remaining_shuffle_deck = vec!["later.jpg".into()];
            assert!(
                state
                    .accept_state(monitors.clone(), config.clone())
                    .is_none()
            );
        }

        let WallpaperMode::Slideshow { transition, .. } =
            &mut config.monitors.get_mut("one").unwrap().mode
        else {
            unreachable!();
        };
        *transition = SlideshowTransition::Crossfade { duration_ms: 2000 };
        assert!(matches!(
            state.accept_state(monitors, config),
            Some(WallpaperDraft::Slideshow {
                crossfade: true,
                ..
            })
        ));
    }
}
