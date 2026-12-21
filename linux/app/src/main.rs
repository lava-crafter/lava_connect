// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(unsafe_op_in_unsafe_fn)]
mod display;
mod link;
mod platform;
mod settings;
mod theme;
use anyhow::{Context, Result, bail};
use lava_core::{
    Command, CoreConfig, CoreEvent, CoreHandle, DEFAULT_GROUP_ID, DEFAULT_PORT, Snapshot,
};
use settings::UiSettings;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
slint::include_modules!();

/// Set once the Slint catalog has been chosen, so Rust-side text always matches the UI.
static CHINESE: OnceLock<bool> = OnceLock::new();

/// True when the UI is in Chinese; used for text produced outside Slint (tray menu, platform
/// errors, the Default group's name). Slint strings go through the bundled gettext catalog.
pub fn chinese() -> bool {
    *CHINESE.get_or_init(|| translation_locale().is_some())
}

/// Pick the English or Chinese variant of a message produced in Rust.
pub fn t(en: &'static str, zh: &'static str) -> &'static str {
    if chinese() { zh } else { en }
}

/// The bundled Slint catalog for the user's locale, if any. Only zh_CN ships, so every Chinese
/// locale (zh_TW, zh_HK, plain zh) uses it, like Android's values-zh.
fn translation_locale() -> Option<&'static str> {
    let locale = locale()?;
    (locale == "zh" || locale.starts_with("zh_")).then_some("zh_CN")
}

fn locale() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty() && value != "C" && value != "POSIX")
        .map(|value| {
            value
                .split([':', '.', '@'])
                .next()
                .unwrap_or_default()
                .to_owned()
        })
}

enum Intent {
    Core(Command),
    SendClipboard,
    SendText(String),
    Copy(String),
    /// Restart the core on another UDP port.
    Restart(u16),
    Show,
    Pause,
    Quit,
}

/// Status line messages; the numbers match `App.status-text` in ui/app.slint.
#[derive(Clone, Copy)]
enum StatusKind {
    Discovering = 0,
    Paused = 1,
    Resumed = 2,
    Received = 3,
    Error = 4,
    ResumeFirst = 5,
    Copied = 6,
    Sent = 7,
    Listening = 8,
}

#[derive(Clone)]
struct Status {
    kind: StatusKind,
    detail: String,
}

impl Status {
    fn new(kind: StatusKind) -> Self {
        Status {
            kind,
            detail: String::new(),
        }
    }
    fn error(error: impl ToString) -> Self {
        Status {
            kind: StatusKind::Error,
            detail: error.to_string(),
        }
    }
}

struct Tray {
    tx: mpsc::Sender<Intent>,
}
impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "lava-connect".into()
    }
    fn title(&self) -> String {
        "Lava Connect".into()
    }
    fn icon_name(&self) -> String {
        "lava-connect".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data: include_bytes!("../../packaging/desktop/lava-connect-tray.argb").to_vec(),
        }]
    }
    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.tx.send(Intent::Show);
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        [
            (t("Open Lava Connect", "打开 Lava Connect"), 0),
            (t("Send clipboard", "发送剪贴板"), 1),
            (t("Pause / resume sync", "暂停 / 恢复同步"), 2),
            (t("Quit", "退出"), 3),
        ]
        .into_iter()
        .map(|(label, action)| {
            StandardItem {
                label: label.into(),
                activate: Box::new(move |tray: &mut Self| {
                    let _ = tray.tx.send(match action {
                        0 => Intent::Show,
                        1 => Intent::SendClipboard,
                        2 => Intent::Pause,
                        _ => Intent::Quit,
                    });
                }),
                ..Default::default()
            }
            .into()
        })
        .collect()
    }
}

thread_local! {
    /// Last snapshot seen by the UI thread, so filtering and selection can re-render
    /// without waiting for the controller's next poll.
    static LAST_SNAPSHOT: RefCell<Option<Snapshot>> = const { RefCell::new(None) };
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let (mut config, headless) = arguments()?;
    let (mut core, status) = match CoreHandle::start(config.clone()) {
        Ok(core) => (core, Status::new(StatusKind::Discovering)),
        // Another program may hold the saved port; keep syncing on a random one instead of
        // refusing to start. A second failure (e.g. identity lock) is the real error.
        Err(error) if config.listen_port != 0 => {
            let message = format!(
                "{} {}: {error:#}",
                t("Unable to listen on port", "无法监听端口"),
                config.listen_port
            );
            eprintln!("{message}");
            config.listen_port = 0;
            (CoreHandle::start(config.clone())?, Status::error(message))
        }
        Err(error) => return Err(error),
    };
    let (tx, rx) = mpsc::channel();
    let signal = tx.clone();
    ctrlc::set_handler(move || {
        let _ = signal.send(Intent::Quit);
    })?;
    let stopped = Arc::new(AtomicBool::new(false));
    if headless {
        controller(&mut core, config, rx, tx.clone(), None, stopped, status);
        return Ok(());
    }
    let ui = MainWindow::new()?;
    // Must run after the first component exists. Slint already guessed a catalog from
    // sys-locale, which reads the environment in a different order than locale(); select
    // explicitly so the Slint UI and the Rust-side text always agree.
    let translated = translation_locale()
        .is_some_and(|catalog| slint::select_bundled_translation(catalog).is_ok());
    if !translated {
        let _ = slint::select_bundled_translation("");
    }
    let _ = CHINESE.set(translated);
    let settings = Rc::new(RefCell::new(UiSettings::load()));
    apply_appearance(&ui, &settings.borrow());
    {
        let s = settings.borrow();
        let app = ui.global::<App>();
        app.set_version(env!("CARGO_PKG_VERSION").into());
        app.set_default_port(DEFAULT_PORT.into());
        // The saved port, not `config.listen_port`: that may be a `--port` override or the
        // random-port fallback after the saved one could not be bound.
        app.set_port_setting(s.listen_port.into());
        app.set_page(match s.page {
            1 => Page::Groups,
            2 => Page::Settings,
            _ => Page::Devices,
        });
        ui.window()
            .set_size(slint::LogicalSize::new(s.width as f32, s.height as f32));
    }
    wire_callbacks(&ui, &tx, &settings);

    let tray_available = Arc::new(AtomicBool::new(false));
    let available = tray_available.clone();
    let send = tx.clone();
    let tray = std::thread::spawn(move || {
        use ksni::TrayMethods;
        let runtime = tokio::runtime::Runtime::new().expect("tray runtime");
        runtime.block_on(async {
            match (Tray { tx: send }).spawn().await {
                Ok(handle) => {
                    available.store(true, Ordering::Relaxed);
                    std::future::pending::<()>().await;
                    drop(handle);
                }
                Err(error) => eprintln!(
                    "{}: {error}",
                    t(
                        "System tray unavailable; closing the window stops syncing",
                        "系统托盘不可用；关闭窗口会停止同步"
                    )
                ),
            }
        });
    });
    let hide_weak = ui.as_weak();
    let hide_settings = settings.clone();
    let hide_tray = tray_available.clone();
    ui.global::<App>().on_hide_window(move || {
        if !hide_tray.load(Ordering::Relaxed) {
            return;
        }
        if let Some(ui) = hide_weak.upgrade() {
            remember_size(&ui, &hide_settings);
            let _ = ui.hide();
        }
    });
    let close_weak = ui.as_weak();
    let close_settings = settings.clone();
    let send = tx.clone();
    ui.window().on_close_requested(move || {
        if let Some(ui) = close_weak.upgrade() {
            remember_size(&ui, &close_settings);
        }
        if tray_available.load(Ordering::Relaxed) {
            if let Some(ui) = close_weak.upgrade() {
                let _ = ui.hide();
            }
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            let _ = send.send(Intent::Quit);
            slint::CloseRequestResponse::HideWindow
        }
    });
    let weak = ui.as_weak();
    let intents = tx.clone();
    let worker = std::thread::spawn(move || {
        controller(&mut core, config, rx, intents, Some(weak), stopped, status)
    });
    ui.show()?;
    slint::run_event_loop_until_quit()?;
    remember_size(&ui, &settings);
    let _ = tx.send(Intent::Quit);
    let _ = worker.join();
    // The tray's runtime exits with the process; never block UI shutdown on D-Bus.
    drop(tray);
    Ok(())
}

fn remember_size(ui: &MainWindow, settings: &RefCell<UiSettings>) {
    let window = ui.window();
    if !window.is_visible() {
        return;
    }
    let size = window.size().to_logical(window.scale_factor());
    let mut s = settings.borrow_mut();
    s.width = size.width.round() as u32;
    s.height = size.height.round() as u32;
    s.save();
}

fn apply_appearance(ui: &MainWindow, s: &UiSettings) {
    let theme = ui.global::<Theme>();
    let index = s.accent_index.min(theme::ACCENT_PRESETS.len() - 1);
    let accent = theme::Rgb::hex(theme::ACCENT_PRESETS[index]);
    theme.set_light(theme::Scheme::new(false, accent).to_slint());
    theme.set_dark(theme::Scheme::new(true, accent).to_slint());
    theme.set_mode(s.theme_mode);
    theme.set_square(s.square);
    theme.set_accent_index(index as i32);
    theme.set_accents(ModelRc::new(VecModel::from(
        theme::ACCENT_PRESETS
            .iter()
            .map(|&hex| theme::slint_color(theme::Rgb::hex(hex)))
            .collect::<Vec<_>>(),
    )));
}

fn wire_callbacks(ui: &MainWindow, tx: &mpsc::Sender<Intent>, settings: &Rc<RefCell<UiSettings>>) {
    let app = ui.global::<App>();
    let core = |command: Command| Intent::Core(command);

    let send = tx.clone();
    app.on_device_action(move |action, id, code| {
        let device_id = id.to_string();
        let command = match action.as_str() {
            "confirm" => Command::ConfirmPair {
                device_id,
                pairing_code: code.to_string(),
            },
            "cancel" => Command::CancelPair { device_id },
            "unpair" => Command::Unpair { device_id },
            _ => Command::Pair { device_id },
        };
        let _ = send.send(core(command));
    });
    let send = tx.clone();
    app.on_capability(move |id, capability, enabled| {
        let _ = send.send(core(Command::SetCapability {
            device_id: id.to_string(),
            capability,
            enabled,
        }));
    });
    let send = tx.clone();
    app.on_stop_display(move |id| {
        let _ = send.send(core(Command::StopDisplay {
            device_id: id.to_string(),
        }));
    });
    let send = tx.clone();
    app.on_link(move |id, start| {
        let device_id = id.to_string();
        let _ = send.send(core(if start {
            Command::StartLink { device_id }
        } else {
            Command::StopLink { device_id }
        }));
    });
    let send = tx.clone();
    app.on_prefer_direct(move |id, enabled| {
        let _ = send.send(core(Command::SetPreferDirect {
            device_id: id.to_string(),
            enabled,
        }));
    });
    let send = tx.clone();
    app.on_group_action(move |action, name, group_id| {
        let command = match action.as_str() {
            "create" => Command::CreateGroup {
                name: name.trim().to_string(),
            },
            "join" => Command::JoinGroup {
                group_id: group_id.trim().to_string(),
                name: name.trim().to_string(),
            },
            "select" => Command::SelectGroup {
                group_id: group_id.to_string(),
            },
            "delete" => Command::DeleteGroup {
                group_id: group_id.to_string(),
            },
            _ => return,
        };
        let _ = send.send(core(command));
    });
    let send = tx.clone();
    app.on_group_member(move |group_id, device_id, enabled| {
        let _ = send.send(core(Command::SetGroupMember {
            group_id: group_id.to_string(),
            device_id: device_id.to_string(),
            enabled,
        }));
    });
    let send = tx.clone();
    app.on_send_clipboard(move || {
        let _ = send.send(Intent::SendClipboard);
    });
    let send = tx.clone();
    app.on_send_text(move |text| {
        let _ = send.send(Intent::SendText(text.to_string()));
    });
    let send = tx.clone();
    app.on_toggle_pause(move || {
        let _ = send.send(Intent::Pause);
    });
    let send = tx.clone();
    app.on_copy(move |text| {
        let _ = send.send(Intent::Copy(text.to_string()));
    });
    let send = tx.clone();
    app.on_add_device(move |ip, port| {
        let address = with_port(ip.trim(), port.trim());
        let _ = send.send(core(Command::AddAddress { address }));
    });
    let send = tx.clone();
    let weak = ui.as_weak();
    let s = settings.clone();
    app.on_set_port(move |text| {
        // Same rule as App.valid-port: 0 (random) or an unprivileged port.
        let Ok(port) = text.trim().parse::<u16>() else {
            return;
        };
        if port != 0 && port < 1024 {
            return;
        }
        // Saved even if it cannot be bound right now, as on Android: a port held by another
        // program is usually free again later, and every start tries the saved port first.
        if let Some(ui) = weak.upgrade() {
            ui.global::<App>().set_port_setting(port.into());
        }
        let mut settings = s.borrow_mut();
        settings.listen_port = port;
        settings.save();
        let _ = send.send(Intent::Restart(port));
    });
    let send = tx.clone();
    app.on_quit(move || {
        let _ = send.send(Intent::Quit);
    });

    let weak = ui.as_weak();
    app.on_select_device(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        ui.global::<App>().set_selected_device_id(id);
        render_devices(&ui);
    });
    let weak = ui.as_weak();
    app.on_filter_changed(move |_| {
        if let Some(ui) = weak.upgrade() {
            render_devices(&ui);
        }
    });
    let weak = ui.as_weak();
    app.on_move_selection(move |delta| {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let rows = app.get_devices();
        if rows.row_count() == 0 {
            return;
        }
        let current = app.get_selected_device_id();
        let index = rows.iter().position(|row| row.id == current);
        let next = match index {
            None if delta > 0 => 0,
            None => rows.row_count() - 1,
            Some(i) => (i as i32 + delta).clamp(0, rows.row_count() as i32 - 1) as usize,
        };
        if let Some(row) = rows.row_data(next) {
            app.set_selected_device_id(row.id);
            render_devices(&ui);
        }
    });
    let weak = ui.as_weak();
    let send = tx.clone();
    app.on_activate_selected(move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        if !app.get_has_selected_device() {
            return;
        }
        let device = app.get_selected_device();
        if device.state == "pairing" && !device.code.is_empty() {
            app.set_dialog_device(device);
            app.set_dialog(DialogKind::ConfirmPairing);
        } else if !device.trusted && device.code.is_empty() {
            // Same condition as App.can-pair in ui/app.slint.
            let _ = send.send(Intent::Core(Command::Pair {
                device_id: device.id.to_string(),
            }));
        }
    });

    let weak = ui.as_weak();
    let s = settings.clone();
    app.on_appearance_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let theme = ui.global::<Theme>();
        let mut settings = s.borrow_mut();
        settings.theme_mode = theme.get_mode();
        settings.accent_index = theme.get_accent_index().max(0) as usize;
        settings.square = theme.get_square();
        settings.save();
        apply_appearance(&ui, &settings);
    });
    let weak = ui.as_weak();
    let s = settings.clone();
    app.on_page_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut settings = s.borrow_mut();
        settings.page = match ui.global::<App>().get_page() {
            Page::Devices => 0,
            Page::Groups => 1,
            Page::Settings => 2,
        };
        settings.save();
    });
}

fn controller(
    core: &mut CoreHandle,
    mut config: CoreConfig,
    rx: mpsc::Receiver<Intent>,
    intents: mpsc::Sender<Intent>,
    ui: Option<slint::Weak<MainWindow>>,
    stopped: Arc<AtomicBool>,
    mut status: Status,
) {
    let core_sender: display::CoreSender = Arc::new(move |command| {
        let _ = intents.send(Intent::Core(command));
    });
    let mut displays = display::DisplayManager::new(core_sender.clone());
    let mut links = link::LinkManager::new(core_sender);
    let mut paused = false;
    let mut previous: Option<(String, Vec<u8>)> = None;
    while !stopped.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(600)) {
            Ok(Intent::Quit) => break,
            Ok(Intent::Pause) => {
                paused = !paused;
                status = Status::new(if paused {
                    StatusKind::Paused
                } else {
                    StatusKind::Resumed
                });
            }
            Ok(Intent::Show) => {
                if let Some(ui) = &ui {
                    let _ = ui.upgrade_in_event_loop(|ui| {
                        let _ = ui.show();
                    });
                }
            }
            Ok(Intent::Restart(port)) => {
                status = restart(core, &mut config, port);
            }
            Ok(Intent::Core(command)) => {
                if let Err(error) = core.command(command) {
                    status = Status::error(error);
                }
            }
            Ok(Intent::SendClipboard) => match platform::read_clipboard() {
                Ok((mime_type, data)) if !paused => {
                    status = match core.command(Command::SendClipboard { mime_type, data }) {
                        Ok(()) => Status::new(StatusKind::Sent),
                        Err(error) => Status::error(error),
                    };
                }
                Ok(_) => status = Status::new(StatusKind::ResumeFirst),
                Err(error) => status = Status::error(error),
            },
            Ok(Intent::SendText(text)) if !paused => {
                status = match core.command(Command::SendClipboard {
                    mime_type: "text/plain".into(),
                    data: text.into_bytes(),
                }) {
                    Ok(()) => Status::new(StatusKind::Sent),
                    Err(error) => Status::error(error),
                };
            }
            Ok(Intent::SendText(_)) => status = Status::new(StatusKind::ResumeFirst),
            Ok(Intent::Copy(text)) => {
                let data = text.into_bytes();
                status = match platform::write_clipboard("text/plain", &data) {
                    Ok(()) => {
                        // Copying an ID is a local action; don't sync it as a new clipboard item.
                        previous = Some(("text/plain".into(), data));
                        Status::new(StatusKind::Copied)
                    }
                    Err(error) => Status::error(error),
                };
            }
            Err(mpsc::RecvTimeoutError::Disconnected) if ui.is_some() => break,
            _ => {}
        }
        for event in core.drain_events() {
            match event {
                CoreEvent::DisplayRequested { .. }
                | CoreEvent::DisplayStarted { .. }
                | CoreEvent::DisplayStopped { .. } => {
                    if let CoreEvent::DisplayStopped { reason, .. } = &event
                        && !display::normal_stop(reason)
                    {
                        status = Status::error(format!(
                            "{}: {reason}",
                            t("Second screen stopped", "扩展屏已停止")
                        ));
                    }
                    displays.handle(
                        &event,
                        |session_id| core.take_display(session_id),
                        |device_id| {
                            core.snapshot()
                                .devices
                                .into_iter()
                                .find(|d| d.id == device_id)
                                .map(|d| d.name)
                        },
                    );
                }
                CoreEvent::ClipboardReceived {
                    mime_type,
                    data,
                    content_hash,
                    group_id,
                    device_id,
                } if !paused => {
                    let current = core.snapshot();
                    if current.active_group_id != group_id
                        || !current
                            .devices
                            .iter()
                            .any(|d| d.id == device_id && d.trusted)
                        || !current
                            .groups
                            .iter()
                            .any(|g| g.id == group_id && g.members.contains(&device_id))
                    {
                        continue;
                    }
                    if let Err(error) = core.command(Command::MarkClipboardApplied { content_hash })
                    {
                        status = Status::error(error);
                        continue;
                    }
                    match platform::write_clipboard(&mime_type, &data) {
                        Ok(()) => {
                            previous = Some((mime_type, data));
                            status = Status::new(StatusKind::Received);
                        }
                        Err(error) => status = Status::error(error),
                    }
                }
                CoreEvent::LinkRequested { .. } | CoreEvent::LinkReleased { .. } => {
                    if let CoreEvent::LinkReleased { reason, .. } = &event
                        && !matches!(reason.as_str(), "stopped" | "idle" | "service stopped")
                    {
                        status = Status::error(format!(
                            "{}: {reason}",
                            t("Wi-Fi Direct ended", "Wi-Fi 直连已结束")
                        ));
                    }
                    links.handle(&event);
                }
                CoreEvent::Error { message } => status = Status::error(message),
                _ => {}
            }
        }
        let snapshot = core.snapshot();
        if !paused && snapshot.devices.iter().any(|d| d.state == "connected") {
            match platform::read_clipboard() {
                Ok((mime, data)) => {
                    if previous.as_ref() != Some(&(mime.clone(), data.clone())) {
                        previous = Some((mime.clone(), data.clone()));
                        if let Err(error) = core.command(Command::SendClipboard {
                            mime_type: mime,
                            data,
                        }) {
                            status = Status::error(error);
                        }
                    }
                }
                Err(error) => status = Status::error(error),
            }
        }
        if let Some(ui) = &ui {
            let message = status.clone();
            let _ = ui.upgrade_in_event_loop(move |ui| update_ui(&ui, snapshot, &message, paused));
        }
    }
    displays.stop_all();
    links.stop_all();
    core.stop();
    stopped.store(true, Ordering::Relaxed);
    if ui.is_some() {
        let _ = slint::quit_event_loop();
    }
}

/// Restarts the core on `port`. If the port cannot be bound, the previous port is restored so
/// syncing continues; the returned status explains what happened.
fn restart(core: &mut CoreHandle, config: &mut CoreConfig, port: u16) -> Status {
    let previous = config.listen_port;
    // The identity lock must be released before the new core takes it.
    core.stop();
    config.listen_port = port;
    match CoreHandle::start(config.clone()) {
        Ok(new) => {
            *core = new;
            Status {
                kind: StatusKind::Listening,
                detail: core.listen_port().to_string(),
            }
        }
        Err(error) => {
            config.listen_port = previous;
            let message = format!(
                "{} {port}: {error:#}",
                t("Unable to listen on port", "无法监听端口")
            );
            match CoreHandle::start(config.clone()) {
                Ok(new) => *core = new,
                Err(again) => return Status::error(format!("{message}; {again:#}")),
            }
            Status::error(message)
        }
    }
}

/// Combines the dialog's address and port fields. An address that already carries a port
/// (`1.2.3.4:5`, `[2001:db8::1]:5`) wins; bare IPv6 gets the brackets a port requires. The core
/// parses and validates the result. Same rule as `withPort` in Android's AddDeviceDialog.kt.
fn with_port(host: &str, port: &str) -> String {
    if port.is_empty() {
        return host.to_owned();
    }
    if host.starts_with('[') {
        return if host.ends_with(']') {
            format!("{host}:{port}")
        } else {
            host.to_owned()
        };
    }
    match host.matches(':').count() {
        0 => format!("{host}:{port}"),
        1 => host.to_owned(),
        _ => format!("[{host}]:{port}"),
    }
}

fn group_name(id: &str, name: &str) -> String {
    if id == DEFAULT_GROUP_ID {
        t("Default", "默认").into()
    } else {
        name.into()
    }
}

fn update_ui(ui: &MainWindow, snapshot: Snapshot, status: &Status, paused: bool) {
    let app = ui.global::<App>();
    app.set_paused(paused);
    app.set_status_kind(status.kind as i32);
    app.set_status_detail(status.detail.clone().into());
    // The controller posts every tick; only rebuild models when the core's state changed.
    let unchanged = LAST_SNAPSHOT.with(|last| last.borrow().as_ref() == Some(&snapshot));
    if unchanged {
        return;
    }
    app.set_identity(snapshot.device_id.clone().into());
    app.set_listen_port(snapshot.listen_port.into());
    let addresses = snapshot
        .addresses
        .iter()
        .map(slint::SharedString::from)
        .collect::<Vec<_>>();
    if !same_rows(&app.get_local_addresses(), &addresses) {
        app.set_local_addresses(ModelRc::new(VecModel::from(addresses)));
    }
    app.set_local_name(snapshot.device_name.clone().into());
    app.set_connected_count(
        snapshot
            .devices
            .iter()
            .filter(|d| d.state == "connected")
            .count() as i32,
    );
    app.set_active_group_id(snapshot.active_group_id.clone().into());
    app.set_active_group_name(
        snapshot
            .groups
            .iter()
            .find(|g| g.id == snapshot.active_group_id)
            .map(|g| group_name(&g.id, &g.name))
            .unwrap_or_default()
            .into(),
    );
    let groups = snapshot
        .groups
        .iter()
        .map(|g| GroupRow {
            id: g.id.clone().into(),
            name: group_name(&g.id, &g.name).into(),
            members: g.members.len() as i32,
        })
        .collect::<Vec<_>>();
    if !same_rows(&app.get_groups(), &groups) {
        app.set_groups(ModelRc::new(VecModel::from(groups)));
    }
    LAST_SNAPSHOT.with(|last| *last.borrow_mut() = Some(snapshot));
    render_devices(ui);
}

fn device_row(d: &lava_core::Device) -> DeviceRow {
    DeviceRow {
        id: d.id.clone().into(),
        name: d.name.clone().into(),
        platform: d.platform.clone().into(),
        state: d.state.clone().into(),
        trusted: d.trusted,
        code: d.pairing_code.clone().unwrap_or_default().into(),
        text_enabled: d.text_enabled,
        image_enabled: d.image_enabled,
        in_group: d.sync_in_group,
        group_compatible: d.group_compatible,
        display_supported: d.display_supported,
        display_enabled: d.display_enabled,
        display_state: d.display_state.clone().into(),
        link: d.link.clone().into(),
        direct_supported: d.direct_supported,
        direct_enabled: d.direct_enabled,
        direct_ready: d.direct_ready,
        direct_state: d.direct_state.clone().into(),
        direct_frequency: d.direct_frequency_mhz as i32,
        prefer_direct: d.prefer_direct,
        link_reason: link_reason(d).into(),
    }
}

/// Why the connection uses its path, after the core chose one (docs/link-selection.md).
fn link_reason(d: &lava_core::Device) -> String {
    if d.state != "connected" {
        return String::new();
    }
    let rate = |kbps: u32| format!("{:.1} Mbit/s", f64::from(kbps) / 1000.0);
    match d.link_reason.as_str() {
        "lan_sufficient" => format!(
            "{} ({})",
            t("Using the LAN: it is fast enough", "使用局域网：速度足够"),
            rate(d.lan_kbps)
        ),
        "lan_slow" => format!(
            "{} ({}, {} {})",
            t(
                "Using Wi-Fi Direct: the LAN was too slow",
                "使用直连：局域网太慢"
            ),
            rate(d.lan_kbps),
            t("direct", "直连"),
            rate(d.direct_kbps)
        ),
        "direct_not_faster" => t(
            "Using the LAN: Wi-Fi Direct was not faster",
            "使用局域网：直连并不更快",
        )
        .into(),
        "direct_unreachable" => t(
            "Using the LAN: Wi-Fi Direct could not be used here",
            "使用局域网：这里用不了直连",
        )
        .into(),
        "direct_slow" => t(
            "Back on the LAN: Wi-Fi Direct slowed down",
            "已回到局域网：直连变慢了",
        )
        .into(),
        "remembered" => t(
            "Chosen as last time at this place",
            "按上次在此处的结果选择",
        )
        .into(),
        "preferred" => t("Using Wi-Fi Direct as set", "按设置使用直连").into(),
        "timed_out" => t(
            "Choosing the connection took too long; kept the current one",
            "选择连接超时，保持当前连接",
        )
        .into(),
        _ => String::new(),
    }
}

/// True when `model` already holds exactly `rows`, so replacing it would only reset the repeater.
fn same_rows<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, rows: &[T]) -> bool {
    model.row_count() == rows.len() && model.iter().zip(rows).all(|(a, b)| a == *b)
}

/// Applies the filter to the device list and refreshes the selected device's details.
fn render_devices(ui: &MainWindow) {
    LAST_SNAPSHOT.with(|last| {
        if let Some(snapshot) = last.borrow().as_ref() {
            render_snapshot_devices(ui, snapshot);
        }
    });
}

fn render_snapshot_devices(ui: &MainWindow, snapshot: &Snapshot) {
    let app = ui.global::<App>();
    let filter = app.get_filter_text().to_lowercase();
    let rows = snapshot
        .devices
        .iter()
        .filter(|d| {
            filter.is_empty()
                || d.name.to_lowercase().contains(&filter)
                || d.id.to_lowercase().contains(&filter)
                || d.platform.to_lowercase().contains(&filter)
        })
        .map(device_row)
        .collect::<Vec<_>>();
    if !same_rows(&app.get_devices(), &rows) {
        app.set_devices(ModelRc::new(VecModel::from(rows)));
    }
    // The Groups page lists members from this unfiltered list, not from the filtered one.
    let trusted = snapshot
        .devices
        .iter()
        .filter(|d| d.trusted)
        .map(device_row)
        .collect::<Vec<_>>();
    if !same_rows(&app.get_trusted_devices(), &trusted) {
        app.set_trusted_devices(ModelRc::new(VecModel::from(trusted)));
    }
    let selected = app.get_selected_device_id();
    match snapshot.devices.iter().find(|d| d.id == selected.as_str()) {
        Some(device) => {
            let row = device_row(device);
            if app.get_selected_device() != row {
                app.set_selected_device(row);
            }
            app.set_has_selected_device(true);
        }
        None => app.set_has_selected_device(false),
    }
    refresh_dialog_device(&app, snapshot);
}

/// Keeps the confirm-pairing and unpair dialogs on the device's current state. A pairing
/// dialog closes once that pairing ends (peer cancelled, paired, disconnected), and shows the
/// new code if pairing restarted, so the user never confirms a code the peer no longer shows.
fn refresh_dialog_device(app: &App, snapshot: &Snapshot) {
    let dialog = app.get_dialog();
    if !matches!(dialog, DialogKind::ConfirmPairing | DialogKind::Unpair) {
        return;
    }
    let id = app.get_dialog_device().id;
    let current = snapshot
        .devices
        .iter()
        .find(|d| d.id == id.as_str())
        .filter(|d| match dialog {
            DialogKind::ConfirmPairing => d.state == "pairing" && d.pairing_code.is_some(),
            _ => d.trusted,
        });
    match current {
        Some(device) => {
            let row = device_row(device);
            if app.get_dialog_device() != row {
                app.set_dialog_device(row);
            }
        }
        None => app.set_dialog(DialogKind::None),
    }
}

fn arguments() -> Result<(CoreConfig, bool)> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".local/share"));
    let mut config = CoreConfig {
        storage_dir: data.join("lava-connect"),
        device_name: std::env::var("HOSTNAME").unwrap_or_else(|_| "Lava Desktop".into()),
        platform: "linux".into(),
        // Saved in Settings; `--port` overrides it for this run only.
        listen_port: UiSettings::load().listen_port,
        storage_key: None,
        discovery: true,
        wifi_direct: link::support(),
        // No application syncs data through the Linux app.
        data_sync: false,
    };
    let mut headless = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless" => headless = true,
            "--no-discovery" => config.discovery = false,
            "--data-dir" => {
                config.storage_dir = args.next().context("missing --data-dir value")?.into()
            }
            "--name" => config.device_name = args.next().context("missing --name value")?,
            "--port" => {
                config.listen_port = args.next().context("missing --port value")?.parse()?
            }
            "--second-screen-test" => {
                let size = args
                    .next()
                    .context("missing --second-screen-test value, e.g. 2560x1600")?;
                let (width, height) = size
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    .context("size must look like 2560x1600")?;
                let result = display::self_test(width, height, 320, 8);
                if let Err(error) = &result {
                    eprintln!("Second screen test failed: {error:#}");
                }
                std::process::exit(result.is_err() as i32);
            }
            "--help" | "-h" => {
                println!(
                    "lava-connect [--headless] [--name NAME] [--data-dir PATH] [--port PORT] [--no-discovery]"
                );
                println!(
                    "  --port PORT  UDP port to listen on (default {DEFAULT_PORT}, or the one saved in Settings; 0 = random)"
                );
                println!(
                    "  --second-screen-test WxH  create a temporary KWin virtual output and encode it for 8 s"
                );
                std::process::exit(0);
            }
            _ => bail!("unknown argument: {arg}"),
        }
    }
    Ok((config, headless))
}

#[cfg(test)]
mod tests {
    use super::with_port;

    #[test]
    fn address_and_port_fields_combine_for_ipv4_and_ipv6() {
        for (host, port, expected) in [
            ("192.168.1.20", "45893", "192.168.1.20:45893"),
            ("192.168.1.20:5000", "45893", "192.168.1.20:5000"),
            ("192.168.1.20", "", "192.168.1.20"),
            ("2001:db8::1", "45893", "[2001:db8::1]:45893"),
            ("fe80::1%wlan0", "45893", "[fe80::1%wlan0]:45893"),
            ("[2001:db8::1]", "45893", "[2001:db8::1]:45893"),
            ("[2001:db8::1]:5000", "45893", "[2001:db8::1]:5000"),
            ("2001:db8::1", "", "2001:db8::1"),
        ] {
            assert_eq!(with_port(host, port), expected, "{host} + {port}");
        }
    }
}
