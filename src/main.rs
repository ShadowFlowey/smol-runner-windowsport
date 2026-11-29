use adw::prelude::*;
use alpine_launcher::apps::{self, AppEntry};
use alpine_launcher::config;
use alpine_launcher::event::UiEvent;
#[cfg(windows)]
use alpine_launcher::protocol;
#[cfg(unix)]
use alpine_launcher::provision;
#[cfg(unix)]
use alpine_launcher::provision::Provisioner;
use alpine_launcher::sandbox;
use alpine_launcher::settings::{self, Settings};
#[cfg(windows)]
use alpine_launcher::updater;
use alpine_launcher::vnc;
#[cfg(windows)]
use alpine_launcher::wsl;
use gtk4 as gtk;
use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::{gdk, gio};
use libadwaita as adw;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
#[cfg(windows)]
use std::sync::Arc;
use std::thread;

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

struct State {
    install_dir: PathBuf,
    apps: Vec<AppEntry>,
    editing_id: Option<String>,
    new_image: Option<PathBuf>,
    new_icon: Option<PathBuf>,
    sandbox: Option<sandbox::SandboxHandle>,
    input: Option<vnc::VncInput>,
    settings: Settings,
    /// Чтобы диалог обновления не появлялся повторно в этой сессии.
    #[allow(dead_code)]
    update_offered: bool,
}

struct Widgets {
    state: Rc<RefCell<State>>,
    tx: Sender<UiEvent>,
    window: adw::ApplicationWindow,
    stack: gtk::Stack,
    title: gtk::Label,
    back: gtk::Button,
    apps_group: adw::PreferencesGroup,
    app_rows: RefCell<Vec<adw::ActionRow>>,
    form_icon: gtk::Image,
    form_name: gtk::Entry,
    form_args: gtk::Entry,
    form_image_row: adw::ActionRow,
    form_icon_row: adw::ActionRow,
    form_error: gtk::Label,
    progress_status: gtk::Label,
    progress_bar: gtk::ProgressBar,
    spinner: gtk::Spinner,
    log: gtk::TextBuffer,
    picture: gtk::Picture,
    log_revealer: gtk::Revealer,
    #[allow(dead_code)]
    settings_switch: adw::SwitchRow,
    #[allow(dead_code)]
    settings_version: adw::ActionRow,
}

fn main() {
    #[cfg(windows)]
    alpine_launcher::wsl::setup_env();
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();

    #[cfg(windows)]
    if args.len() >= 2 && args[1] == "--install-backend" {
        match install_backend_cli() {
            Ok(()) => println!("OK: WSL-бэкенд установлен"),
            Err(e) => {
                eprintln!("FAILED: {e:#}");
                std::process::exit(1);
            }
        }
        return;
    }

    //   alpine-launcher --provision <install-dir>   (Linux)
    //   alpine-launcher.exe --provision             (Windows: WSL-каталог)
    if args.len() >= 2 && args[1] == "--provision" {
        #[cfg(not(windows))]
        if args.len() < 3 {
            eprintln!("FAILED: usage: --provision <install-dir>");
            std::process::exit(1);
        }
        let dir = PathBuf::from(args.get(2).map(String::as_str).unwrap_or("."));
        let (tx, rx) = mpsc::channel::<UiEvent>();
        thread::spawn(move || {
            while let Ok(ev) = rx.recv() {
                match ev {
                    UiEvent::Status(s) | UiEvent::Log(s) | UiEvent::Error(s) => println!("{s}"),
                    UiEvent::Progress(f) => println!("progress: {:.0}%", f * 100.0),
                    _ => {}
                }
            }
        });
        match cli_provision(&dir, tx) {
            Ok(()) => println!("OK: Alpine rootfs ready"),
            Err(e) => {
                eprintln!("FAILED: {e:#}");
                std::process::exit(1);
            }
        }
        return;
    }

    //   alpine-launcher --run-test <install-dir> <appimage>
    if args.len() >= 4 && args[1] == "--run-test" {
        match cli_run_test(Path::new(&args[2]), Path::new(&args[3])) {
            Ok(frames) if frames > 0 => println!("OK: получено кадров: {frames}"),
            Ok(_) => {
                eprintln!("FAILED: ни одного кадра не получено");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("FAILED: {e:#}");
                std::process::exit(1);
            }
        }
        return;
    }

    //   alpine-launcher --vnc-test <socket-path | host:port>
    if args.len() >= 3 && args[1] == "--vnc-test" {
        match vnc::VncClient::connect(&args[2]) {
            Ok(mut client) => match client.next_frame() {
                Ok((w, h, rgba)) => println!("OK: {w}x{h} frame, {} bytes", rgba.len()),
                Err(e) => {
                    eprintln!("FAILED: {e:#}");
                    std::process::exit(1);
                }
            },
            Err(e) => {
                eprintln!("FAILED: {e:#}");
                std::process::exit(1);
            }
        }
        return;
    }

    let (tx, rx) = mpsc::channel::<UiEvent>();
    start_ipc_listener(&tx);
    let rx = Rc::new(RefCell::new(rx));
    let app = adw::Application::builder()
        .application_id(config::APP_ID)
        .build();
    app.connect_activate(move |app| build_ui(app, tx.clone(), rx.clone()));
    app.run();
}

/// Events the session worker needs to see for itself as well as the GUI.
#[cfg(windows)]
fn duplicate_event(event: &UiEvent) -> Option<UiEvent> {
    Some(match event {
        UiEvent::Ready => UiEvent::Ready,
        UiEvent::Exited(code) => UiEvent::Exited(*code),
        UiEvent::Error(text) => UiEvent::Error(text.clone()),
        _ => return None,
    })
}

/// Convert one protocol line emitted by the backend into a GUI event.
#[cfg(windows)]
fn parse_backend_line(line: &str) -> Option<UiEvent> {
    let event = protocol::BackendEvent::from_line(line)?;
    Some(match event {
        protocol::BackendEvent::Status { text } => UiEvent::Status(text),
        protocol::BackendEvent::Log { text } => UiEvent::Log(text),
        protocol::BackendEvent::Progress { value } => UiEvent::Progress(value),
        protocol::BackendEvent::Ready => UiEvent::Ready,
        protocol::BackendEvent::Exited { code } => UiEvent::Exited(code),
        protocol::BackendEvent::Error { text } => UiEvent::Error(text),
    })
}

/// Read JSON-lines from a backend child, forward them and wait for exit.
#[cfg(windows)]
fn forward_backend_output(
    child: &mut std::process::Child,
    tx: Sender<UiEvent>,
) -> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(event) = parse_backend_line(&line) {
                let _ = tx.send(event);
            }
        }
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("бэкенд завершился с кодом {status}")
    }
}

#[cfg(unix)]
fn cli_provision(dir: &Path, tx: Sender<UiEvent>) -> anyhow::Result<()> {
    Provisioner::new(config::rootfs_path(dir), tx).ensure()
}

#[cfg(windows)]
fn cli_provision(_dir: &Path, tx: Sender<UiEvent>) -> anyhow::Result<()> {
    let wsl_dir = wsl::data_dir()?;
    let mut child = wsl::spawn_backend(["provision", wsl_dir.as_str()])?;
    forward_backend_output(&mut child, tx)
}

#[cfg(unix)]
fn cli_run_test(install_dir: &Path, source: &Path) -> anyhow::Result<usize> {
    let (tx, rx) = mpsc::channel::<UiEvent>();
    let entry = make_test_entry(install_dir, source)?;
    let tx2 = tx.clone();
    let id2 = install_dir.to_path_buf();
    thread::spawn(move || {
        let rootfs = config::rootfs_path(&id2);
        let result = Provisioner::new(rootfs, tx2.clone())
            .ensure()
            .and_then(|_| run_sandbox(&id2, &entry, &tx2));
        if let Err(e) = result {
            let _ = tx2.send(UiEvent::Error(format!("{e:#}")));
        }
    });
    let mut frames = 0;
    let mut _keepalive = None;
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
        match ev {
            UiEvent::Frame { width, height, .. } => {
                frames += 1;
                println!("frame {frames}: {width}x{height}");
                break;
            }
            UiEvent::Status(s) | UiEvent::Log(s) => println!("{s}"),
            UiEvent::Error(e) => anyhow::bail!("{e}"),
            UiEvent::Started { handle, input } => {
                _keepalive = Some((handle, input));
                println!("sandbox started");
            }
            _ => {}
        }
    }
    Ok(frames)
}

#[cfg(windows)]
fn cli_run_test(_install_dir: &Path, source: &Path) -> anyhow::Result<usize> {
    wsl::check_backend()?;
    let source_wsl = wsl::to_wsl_path(source)?;
    let wsl_dir = wsl::data_dir()?;
    let vnc_port = wsl::free_port()?;
    let control_port = wsl::free_port()?;
    let host = wsl::wsl_ip().unwrap_or_else(|_| "127.0.0.1".to_string());
    let mut child = wsl::spawn_backend([
        "run",
        wsl_dir.as_str(),
        "test-run",
        source_wsl.as_str(),
        "",
        &vnc_port.to_string(),
        &control_port.to_string(),
    ])?;
    let (tx, rx) = mpsc::channel::<UiEvent>();
    let wait = thread::spawn(move || forward_backend_output(&mut child, tx));
    let mut connected = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(UiEvent::Ready) => {
                connected = true;
                break;
            }
            Ok(UiEvent::Status(s) | UiEvent::Log(s)) => println!("{s}"),
            Ok(UiEvent::Error(e)) => anyhow::bail!("{e}"),
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if !connected {
        anyhow::bail!("бэкенд не подготовил VNC-дисплей вовремя");
    }
    let target = format!("{host}:{vnc_port}");
    let mut client = vnc::VncClient::connect(&target)?;
    let (w, h, rgba) = client.next_frame()?;
    println!("frame 1: {w}x{h} ({} bytes)", rgba.len());
    let _ = TcpStream::connect(format!("{host}:{control_port}"))
        .and_then(|mut s| s.write_all(b"stop\n"));
    let _ = wait.join();
    Ok(1)
}

#[cfg(windows)]
fn install_backend_cli() -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<UiEvent>();
    thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            match ev {
                UiEvent::Status(s) | UiEvent::Log(s) | UiEvent::Error(s) => println!("{s}"),
                _ => {}
            }
        }
    });
    wsl::bootstrap(&tx)
}

/// Один экземпляр лаунчера на пользователя. Второй посылает сигнал первому
/// через TCP-сокет на localhost и завершается, а первый показывает диалог.
/// TCP работает и на Windows, где нет Unix-сокетов.
fn start_ipc_listener(tx: &Sender<UiEvent>) {
    let addr = ("127.0.0.1", config::IPC_PORT);
    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if let Ok(mut stream) = TcpStream::connect(addr) {
                let _ = stream.write_all(b"2");
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
                std::thread::sleep(std::time::Duration::from_millis(150));
                std::process::exit(0);
            }
            log::warn!("не удалось подключиться к существующему IPC-сокету: {e}");
            return;
        }
        Err(e) => {
            log::warn!("не удалось создать IPC-сокет {}: {e}", config::IPC_PORT);
            return;
        }
    };

    let tx2 = tx.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut byte = [0u8; 1];
            if stream.read_exact(&mut byte).is_ok() {
                let _ = tx2.send(UiEvent::SecondInstance);
            }
        }
    });
}

fn build_ui(app: &adw::Application, tx: Sender<UiEvent>, rx: Rc<RefCell<mpsc::Receiver<UiEvent>>>) {
    let install_dir = config::default_install_dir();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(config::APP_NAME)
        .default_width(1000)
        .default_height(780)
        .build();

    let settings = settings::load(&install_dir);
    let state = Rc::new(RefCell::new(State {
        apps: apps::load(&install_dir),
        install_dir,
        editing_id: None,
        new_image: None,
        new_icon: None,
        sandbox: None,
        input: None,
        settings,
        update_offered: false,
    }));

    // ── Страница 1: мои приложения ─────────────────────────────────────
    let add_button = gtk::Button::builder()
        .label("Добавить приложение")
        .halign(gtk::Align::Start)
        .build();
    add_button.add_css_class("suggested-action");
    let apps_caption = gtk::Label::builder()
        .label("Мои приложения")
        .css_classes(vec!["title-1"])
        .halign(gtk::Align::Start)
        .build();
    let apps_desc = gtk::Label::builder()
        .label("Нажмите на приложение, чтобы запустить его в песочнице одним кликом.")
        .css_classes(vec!["dim-label"])
        .halign(gtk::Align::Start)
        .wrap(true)
        .build();
    let apps_group = adw::PreferencesGroup::builder().build();
    let storage_label = state.borrow().install_dir.to_string_lossy().into_owned();
    let storage_row = adw::ActionRow::builder()
        .title("Данные Alpine и приложений")
        .subtitle(storage_label.as_str())
        .build();
    let storage_group = adw::PreferencesGroup::builder().title("Хранилище").build();
    storage_group.add(&storage_row);
    let apps_hint = gtk::Label::builder()
        .label("Данные каждого приложения хранятся отдельно и сохраняются между запусками.")
        .css_classes(vec!["dim-label", "caption"])
        .halign(gtk::Align::Start)
        .wrap(true)
        .build();

    let apps_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_start(24)
        .margin_end(24)
        .margin_top(10)
        .margin_bottom(24)
        .build();
    apps_box.append(&apps_caption);
    apps_box.append(&apps_desc);
    apps_box.append(&add_button);
    apps_box.append(&apps_group);
    apps_box.append(&storage_group);
    apps_box.append(&apps_hint);
    let apps_clamp = adw::Clamp::builder()
        .child(&apps_box)
        .maximum_size(620)
        .build();
    let apps_page = gtk::ScrolledWindow::builder()
        .child(&apps_clamp)
        .vexpand(true)
        .build();

    // ── Страница 2: добавление / настройка ─────────────────────────────
    let form_caption = gtk::Label::builder()
        .label("Новое приложение")
        .css_classes(vec!["title-1"])
        .halign(gtk::Align::Start)
        .build();
    let form_icon = gtk::Image::from_icon_name("package-x-generic-symbolic");
    form_icon.set_pixel_size(48);
    let icon_button = gtk::Button::builder()
        .child(&form_icon)
        .tooltip_text("Выбрать иконку")
        .halign(gtk::Align::Start)
        .build();
    let form_name = gtk::Entry::builder()
        .placeholder_text("Название")
        .hexpand(true)
        .build();
    let form_args = gtk::Entry::builder()
        .placeholder_text("Дополнительные аргументы")
        .hexpand(true)
        .build();
    let form_image_row = adw::ActionRow::builder()
        .title("AppImage")
        .subtitle("Файл не выбран")
        .activatable(true)
        .build();
    let image_button = gtk::Button::builder()
        .label("Выбрать")
        .valign(gtk::Align::Center)
        .build();
    form_image_row.add_suffix(&image_button);
    let form_icon_row = adw::ActionRow::builder()
        .title("Иконка")
        .subtitle("По умолчанию")
        .activatable(true)
        .build();
    let icon_row_button = gtk::Button::builder()
        .label("Выбрать")
        .valign(gtk::Align::Center)
        .build();
    form_icon_row.add_suffix(&icon_row_button);

    let name_row = adw::ActionRow::builder().title("Название").build();
    name_row.add_suffix(&form_name);
    let args_row = adw::ActionRow::builder().title("Аргументы").build();
    args_row.add_suffix(&form_args);
    let form_group = adw::PreferencesGroup::builder().build();
    form_group.add(&name_row);
    form_group.add(&form_image_row);
    form_group.add(&form_icon_row);
    form_group.add(&args_row);

    let form_error = gtk::Label::builder()
        .label("")
        .css_classes(vec!["error"])
        .halign(gtk::Align::Start)
        .wrap(true)
        .build();
    let save_button = gtk::Button::builder()
        .label("Сохранить")
        .halign(gtk::Align::Center)
        .width_request(180)
        .build();
    save_button.add_css_class("suggested-action");
    let cancel_edit = gtk::Button::builder()
        .label("Отмена")
        .halign(gtk::Align::Center)
        .build();
    let form_buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .halign(gtk::Align::Center)
        .build();
    form_buttons.append(&cancel_edit);
    form_buttons.append(&save_button);

    let form_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_start(24)
        .margin_end(24)
        .margin_top(10)
        .margin_bottom(24)
        .build();
    form_box.append(&form_caption);
    form_box.append(&icon_button);
    form_box.append(&form_group);
    form_box.append(&form_error);
    form_box.append(&form_buttons);
    let form_clamp = adw::Clamp::builder()
        .child(&form_box)
        .maximum_size(620)
        .build();
    let edit_page = gtk::ScrolledWindow::builder()
        .child(&form_clamp)
        .vexpand(true)
        .build();

    // ── Страница 3: подготовка ─────────────────────────────────────────
    let spinner = gtk::Spinner::builder()
        .width_request(52)
        .height_request(52)
        .build();
    let progress_title = gtk::Label::builder()
        .label("Готовим песочницу")
        .css_classes(vec!["title-2"])
        .build();
    let progress_status = gtk::Label::builder().label("Начинаем…").wrap(true).build();
    let progress_bar = gtk::ProgressBar::builder().hexpand(true).build();
    let log_view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::Word)
        .build();
    let log = log_view.buffer();
    let log_scroll = gtk::ScrolledWindow::builder()
        .child(&log_view)
        .min_content_height(140)
        .build();
    let log_expander = gtk::Expander::builder()
        .label("Подробности")
        .child(&log_scroll)
        .build();
    let cancel_btn = gtk::Button::builder()
        .label("Отмена")
        .halign(gtk::Align::Center)
        .build();
    let progress_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_start(28)
        .margin_end(28)
        .margin_top(28)
        .margin_bottom(28)
        .valign(gtk::Align::Center)
        .build();
    progress_box.append(&spinner);
    progress_box.append(&progress_title);
    progress_box.append(&progress_status);
    progress_box.append(&progress_bar);
    progress_box.append(&log_expander);
    progress_box.append(&cancel_btn);
    let progress_clamp = adw::Clamp::builder()
        .child(&progress_box)
        .maximum_size(560)
        .build();
    let progress_page = gtk::ScrolledWindow::builder()
        .child(&progress_clamp)
        .vexpand(true)
        .build();

    // ── Страница 4: приложение ─────────────────────────────────────────
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    let display = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .build();
    display.set_focusable(true);
    display.set_can_target(true);
    display.append(&picture);
    let log_view2 = gtk::TextView::builder()
        .buffer(&log)
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::Word)
        .build();
    let log_scroll2 = gtk::ScrolledWindow::builder()
        .child(&log_view2)
        .min_content_height(120)
        .build();
    let log_revealer = gtk::Revealer::builder()
        .child(&log_scroll2)
        .transition_type(gtk::RevealerTransitionType::SlideUp)
        .build();
    let btn_log = gtk::Button::builder().label("Лог").build();
    let btn_stop = gtk::Button::builder().label("Остановить").build();
    btn_stop.add_css_class("destructive-action");
    let bottom = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .margin_start(12)
        .margin_end(12)
        .margin_top(8)
        .margin_bottom(8)
        .build();
    bottom.append(&btn_log);
    bottom.append(&btn_stop);
    let app_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    app_box.append(&display);
    app_box.append(&log_revealer);
    app_box.append(&bottom);

    // ── Страница 5: настройки ──────────────────────────────────────────
    let settings_switch = adw::SwitchRow::builder()
        .title("Проверять обновления")
        .subtitle(&format!("Каждые {} секунд", settings::UPDATE_INTERVAL_SECS))
        .active(state.borrow().settings.auto_update)
        .build();
    let settings_version = adw::ActionRow::builder()
        .title("Текущая версия")
        .subtitle(env!("CARGO_PKG_VERSION"))
        .build();
    let settings_group = adw::PreferencesGroup::builder().title("Обновления").build();
    settings_group.add(&settings_switch);
    settings_group.add(&settings_version);
    #[cfg(windows)]
    {
        let check_now = adw::ActionRow::builder()
            .title("Проверить сейчас")
            .subtitle("Запросить последний релиз с GitHub")
            .activatable(true)
            .build();
        let tx2 = tx.clone();
        let st = state.clone();
        check_now.connect_activated(move |_| {
            let skip = st.borrow().settings.skipped_version.clone();
            updater::check_async(tx2.clone(), skip);
        });
        settings_group.add(&check_now);
    }
    let settings_hint = gtk::Label::builder()
        .label("Обновление устанавливается автоматически: архив скачивается из последнего релиза, а лаунчер перезапускается сам.")
        .css_classes(vec!["dim-label", "caption"])
        .halign(gtk::Align::Start)
        .wrap(true)
        .build();
    let settings_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_start(24)
        .margin_end(24)
        .margin_top(10)
        .margin_bottom(24)
        .build();
    settings_box.append(&settings_group);
    settings_box.append(&settings_hint);
    let settings_clamp = adw::Clamp::builder()
        .child(&settings_box)
        .maximum_size(620)
        .build();
    let settings_page = gtk::ScrolledWindow::builder()
        .child(&settings_clamp)
        .vexpand(true)
        .build();
    {
        let st = state.clone();
        settings_switch.connect_active_notify(move |row| {
            let mut state = st.borrow_mut();
            state.settings.auto_update = row.is_active();
            if let Err(e) = settings::save(&state.install_dir, &state.settings) {
                log::warn!("не удалось сохранить настройки: {e}");
            }
        });
    }

    // ── Стек и шапка ───────────────────────────────────────────────────
    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::SlideLeftRight)
        .transition_duration(250)
        .build();
    stack.add_named(&apps_page, Some("apps"));
    stack.add_named(&edit_page, Some("edit"));
    stack.add_named(&progress_page, Some("progress"));
    stack.add_named(&app_box, Some("app"));
    stack.add_named(&settings_page, Some("settings"));
    stack.set_visible_child_name("apps");

    let title = gtk::Label::builder()
        .label("Alpine Launcher")
        .css_classes(vec!["title"])
        .build();
    let back = gtk::Button::from_icon_name("go-previous-symbolic");
    back.set_tooltip_text(Some("Назад"));
    back.set_visible(false);
    let settings_button = gtk::Button::from_icon_name("settings-symbolic");
    settings_button.set_tooltip_text(Some("Настройки"));
    let header = adw::HeaderBar::builder().title_widget(&title).build();
    header.pack_start(&back);
    header.pack_end(&settings_button);
    let toolbar = adw::ToolbarView::builder().content(&stack).build();
    toolbar.add_top_bar(&header);
    window.set_content(Some(&toolbar));
    window.present();

    let w = Rc::new(Widgets {
        state,
        tx: tx.clone(),
        window: window.clone(),
        stack,
        title,
        back: back.clone(),
        apps_group,
        app_rows: RefCell::new(Vec::new()),
        form_icon,
        form_name,
        form_args,
        form_image_row: form_image_row.clone(),
        form_icon_row: form_icon_row.clone(),
        form_error,
        progress_status,
        progress_bar,
        spinner,
        log,
        picture: picture.clone(),
        log_revealer,
        settings_switch,
        settings_version,
    });
    render_apps(&w);

    // На Windows вся Linux-часть настраивается сама при первом запуске.
    #[cfg(windows)]
    {
        show_page(&w, "progress", "Настраиваем WSL2…", false);
        let tx = w.tx.clone();
        thread::spawn(move || match wsl::bootstrap(&tx) {
            Ok(()) => {
                let _ = tx.send(UiEvent::Bootstrapped);
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Error(format!("{e:#}")));
            }
        });
    }

    // Автопроверка релизов раз в 10 секунд; выключается в настройках.
    #[cfg(windows)]
    {
        let w_timer = w.clone();
        glib::timeout_add_seconds_local(settings::UPDATE_INTERVAL_SECS as u32, move || {
            let (enabled, skip) = {
                let state = w_timer.state.borrow();
                (
                    state.settings.auto_update,
                    state.settings.skipped_version.clone(),
                )
            };
            if enabled {
                updater::check_async(w_timer.tx.clone(), skip);
            }
            glib::ControlFlow::Continue
        });
    }

    // Закрытие окна: остановить песочницу и выйти из GTK-цикла.
    let app_weak = app.downgrade();
    let w_close = w.clone();
    window.connect_close_request(move |_| {
        stop_sandbox(&w_close);
        if let Some(app) = app_weak.upgrade() {
            app.quit();
        }
        glib::Propagation::Proceed
    });

    // ── Насос событий ──────────────────────────────────────────────────
    let w_pump = w.clone();
    let w_poll = w.clone();
    glib::idle_add_local(move || {
        let receiver = rx.borrow();
        while let Ok(ev) = receiver.try_recv() {
            handle_event(&w_pump, ev);
        }
        drop(receiver);
        let exited = {
            let mut st = w_poll.state.borrow_mut();
            st.sandbox.as_mut().and_then(|s| s.try_wait())
        };
        if let Some(code) = exited {
            handle_event(&w_poll, UiEvent::Exited(code));
        }
        glib::ControlFlow::Continue
    });

    // ── Ввод с VNC ─────────────────────────────────────────────────────
    let buttons = Rc::new(RefCell::new(0u8));
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let st = w.state.clone();
    key.connect_key_pressed(move |_, k, _code, _mods| {
        if let Some(input) = st.borrow().input.clone() {
            let _ = input.key(k.into_glib(), true);
        }
        glib::Propagation::Stop
    });
    let st = w.state.clone();
    key.connect_key_released(move |_, k, _code, _mods| {
        if let Some(input) = st.borrow().input.clone() {
            let _ = input.key(k.into_glib(), false);
        }
    });
    display.add_controller(key);

    let click = gtk::GestureClick::new();
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let b = buttons.clone();
    let st = w.state.clone();
    let display_focus = display.clone();
    let picture_pressed = picture.clone();
    click.connect_pressed(move |g, _n, x, y| {
        let btn = g.current_button();
        if (1..=8).contains(&btn) {
            *b.borrow_mut() |= 1 << (btn - 1);
        }
        display_focus.grab_focus();
        if let Some(input) = st.borrow().input.clone() {
            let _ = input.pointer_scaled(
                x,
                y,
                picture_pressed.width() as f64,
                picture_pressed.height() as f64,
                *b.borrow(),
            );
        }
    });
    let b = buttons.clone();
    let st = w.state.clone();
    let picture_release = picture.clone();
    click.connect_released(move |g, _n, x, y| {
        let btn = g.current_button();
        if (1..=8).contains(&btn) {
            *b.borrow_mut() &= !(1 << (btn - 1));
        }
        if let Some(input) = st.borrow().input.clone() {
            let _ = input.pointer_scaled(
                x,
                y,
                picture_release.width() as f64,
                picture_release.height() as f64,
                *b.borrow(),
            );
        }
    });
    picture.add_controller(click);

    let motion = gtk::EventControllerMotion::new();
    motion.set_propagation_phase(gtk::PropagationPhase::Capture);
    let b = buttons.clone();
    let st = w.state.clone();
    let picture_motion = picture.clone();
    motion.connect_motion(move |_, x, y| {
        if let Some(input) = st.borrow().input.clone() {
            let _ = input.pointer_scaled(
                x,
                y,
                picture_motion.width() as f64,
                picture_motion.height() as f64,
                *b.borrow(),
            );
        }
    });
    picture.add_controller(motion);

    // ── Кнопки ─────────────────────────────────────────────────────────
    let ww = w.clone();
    add_button.connect_clicked(move |_| open_new(&ww));
    let ww = w.clone();
    settings_button.connect_clicked(move |_| {
        show_page(&ww, "settings", "Настройки", true);
    });

    let window_edit = window.clone();
    let ww = w.clone();
    image_button.connect_clicked(move |_| {
        let w = ww.clone();
        pick_file(&window_edit, "Выберите AppImage", move |path| {
            w.form_image_row.set_subtitle(&path.to_string_lossy());
            if w.form_name.text().is_empty() {
                let base = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Приложение".into());
                w.form_name.set_text(&base);
            }
            w.state.borrow_mut().new_image = Some(path);
        });
    });
    let image_btn_activate = image_button.clone();
    form_image_row.connect_activated(move |_| image_btn_activate.emit_clicked());

    let window_icon = window.clone();
    let ww = w.clone();
    icon_row_button.connect_clicked(move |_| choose_icon(&window_icon, &ww));

    let window_icon2 = window.clone();
    let ww2 = w.clone();
    icon_button.connect_clicked(move |_| choose_icon(&window_icon2, &ww2));

    let window_icon3 = window.clone();
    let ww3 = w.clone();
    form_icon_row.connect_activated(move |_| choose_icon(&window_icon3, &ww3));

    let ww = w.clone();
    save_button.connect_clicked(move |_| save_app(&ww));
    let ww = w.clone();
    cancel_edit.connect_clicked(move |_| show_page(&ww, "apps", "Мои приложения", false));

    let ww = w.clone();
    cancel_btn.connect_clicked(move |_| {
        stop_sandbox(&ww);
        show_page(&ww, "apps", "Мои приложения", false);
    });
    let ww = w.clone();
    btn_stop.connect_clicked(move |_| {
        stop_sandbox(&ww);
        show_page(&ww, "apps", "Мои приложения", false);
    });
    let ww = w.clone();
    back.connect_clicked(move |_| {
        stop_sandbox(&ww);
        show_page(&ww, "apps", "Мои приложения", false);
    });
    let revealer = w.log_revealer.clone();
    btn_log.connect_clicked(move |_| {
        let now = revealer.reveals_child();
        revealer.set_reveal_child(!now);
    });
}

// ── Вспомогательные функции ────────────────────────────────────────────

fn show_page(w: &Widgets, name: &str, title: &str, show_back: bool) {
    w.stack.set_visible_child_name(name);
    w.title.set_label(title);
    w.back.set_visible(show_back);
    if name == "progress" {
        w.spinner.start();
    } else {
        w.spinner.stop();
    }
}

fn append_log(buffer: &gtk::TextBuffer, text: &str) {
    let mut end = buffer.end_iter();
    buffer.insert(&mut end, &format!("{text}\n"));
}

#[cfg(not(windows))]
fn pick_file<F: Fn(PathBuf) + 'static>(window: &adw::ApplicationWindow, title: &str, cb: F) {
    let dialog = gtk::FileDialog::builder().title(title).build();
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("AppImage files"));
    filter.add_pattern("*.AppImage");
    filter.add_pattern("*.appimage");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    dialog.set_filters(Some(&filters));
    dialog.open(Some(window), gio::Cancellable::NONE, move |result| {
        if let Ok(file) = result {
            if let Some(path) = file.path() {
                cb(path);
            }
        }
    });
}

/// Нативный диалог Windows: GTK4 FileDialog на Windows зависит от portal и
/// GSettings, поэтому в portable-сборке надёжнее использовать Win32-диалог.
#[cfg(windows)]
fn native_open_file(title: &str, label: &str, patterns: &str) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain(Some(0)).collect()
    }

    let title_wide = wide(title);
    let filter_spec = format!("{label}\0{patterns}\0All files\0*.*\0\0");
    let filter_wide: Vec<u16> = filter_spec.encode_utf16().collect();
    let mut file = [0u16; 4096];

    let mut options: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    options.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    options.lpstrFilter = filter_wide.as_ptr();
    options.lpstrFile = file.as_mut_ptr();
    options.nMaxFile = file.len() as u32;
    options.lpstrTitle = title_wide.as_ptr();
    options.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;

    if unsafe { GetOpenFileNameW(&mut options) } == 0 {
        return None;
    }
    let end = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file[..end])))
}

#[cfg(windows)]
fn pick_file<F: Fn(PathBuf) + 'static>(_window: &adw::ApplicationWindow, title: &str, cb: F) {
    if let Some(path) = native_open_file(title, "AppImage files", "*.AppImage;*.appimage") {
        cb(path);
    }
}

#[cfg(not(windows))]
fn pick_icon_file<F: Fn(PathBuf) + 'static>(window: &adw::ApplicationWindow, cb: F) {
    let dialog = gtk::FileDialog::builder().title("Выберите иконку").build();
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Изображения"));
    for pattern in ["*.png", "*.svg", "*.jpg", "*.jpeg", "*.webp"] {
        filter.add_pattern(pattern);
    }
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    dialog.set_filters(Some(&filters));
    dialog.open(Some(window), gio::Cancellable::NONE, move |result| {
        if let Ok(file) = result {
            if let Some(path) = file.path() {
                cb(path);
            }
        }
    });
}

#[cfg(windows)]
fn pick_icon_file<F: Fn(PathBuf) + 'static>(_window: &adw::ApplicationWindow, cb: F) {
    if let Some(path) = native_open_file(
        "Выберите иконку",
        "Изображения",
        "*.png;*.svg;*.jpg;*.jpeg;*.webp",
    ) {
        cb(path);
    }
}

fn choose_icon(window: &adw::ApplicationWindow, w: &Rc<Widgets>) {
    let w = w.clone();
    pick_icon_file(window, move |path| {
        w.form_icon_row.set_subtitle(&path.to_string_lossy());
        w.form_icon.set_from_file(Some(&path));
        w.state.borrow_mut().new_icon = Some(path);
    });
}

fn render_apps(w: &Rc<Widgets>) {
    for row in w.app_rows.borrow_mut().drain(..) {
        w.apps_group.remove(&row);
    }
    let entries = w.state.borrow().apps.clone();
    if entries.is_empty() {
        w.apps_group
            .set_description(Some("Пока нет приложений — нажмите «Добавить приложение»."));
    } else {
        w.apps_group.set_description(None);
    }
    for entry in entries {
        let row = make_app_row(w, &entry);
        w.apps_group.add(&row);
        w.app_rows.borrow_mut().push(row);
    }
}

fn make_app_row(w: &Rc<Widgets>, entry: &AppEntry) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(&entry.name)
        .subtitle("Нажмите, чтобы запустить")
        .activatable(true)
        .build();

    let icon = apps::icon_path(&w.state.borrow().install_dir, entry)
        .filter(|p| p.exists())
        .map(gtk::Image::from_file)
        .unwrap_or_else(|| gtk::Image::from_icon_name("package-x-generic-symbolic"));
    icon.set_pixel_size(36);
    row.add_prefix(&icon);

    let edit = gtk::Button::from_icon_name("edit-symbolic");
    edit.set_tooltip_text(Some("Настроить"));
    let delete = gtk::Button::from_icon_name("user-trash-symbolic");
    delete.set_tooltip_text(Some("Удалить"));
    edit.set_valign(gtk::Align::Center);
    delete.set_valign(gtk::Align::Center);
    row.add_suffix(&edit);
    row.add_suffix(&delete);

    let ww = w.clone();
    let id = entry.id.clone();
    row.connect_activated(move |_| start_session(&ww, &id));
    let ww = w.clone();
    let id = entry.id.clone();
    edit.connect_clicked(move |_| open_edit(&ww, &id));
    let ww = w.clone();
    let id = entry.id.clone();
    delete.connect_clicked(move |_| confirm_delete(&ww, &id));
    row
}

fn open_new(w: &Rc<Widgets>) {
    {
        let mut st = w.state.borrow_mut();
        st.editing_id = None;
        st.new_image = None;
        st.new_icon = None;
    }
    w.form_name.set_text("");
    w.form_args.set_text("");
    w.form_image_row.set_subtitle("Файл не выбран");
    w.form_icon_row.set_subtitle("По умолчанию");
    w.form_icon
        .set_icon_name(Some("package-x-generic-symbolic"));
    w.form_error.set_label("");
    show_page(w, "edit", "Новое приложение", true);
}

fn open_edit(w: &Rc<Widgets>, id: &str) {
    let entry = w.state.borrow().apps.iter().find(|e| e.id == id).cloned();
    let entry = match entry {
        Some(e) => e,
        None => return,
    };
    {
        let mut st = w.state.borrow_mut();
        st.editing_id = Some(id.to_string());
        st.new_image = None;
        st.new_icon = None;
    }
    w.form_name.set_text(&entry.name);
    w.form_args.set_text(&entry.args);
    w.form_image_row
        .set_subtitle("Текущий AppImage (заменить?)");
    match apps::icon_path(&w.state.borrow().install_dir, &entry).filter(|p| p.exists()) {
        Some(p) => {
            w.form_icon_row.set_subtitle(&p.to_string_lossy());
            w.form_icon.set_from_file(Some(&p));
        }
        None => {
            w.form_icon_row.set_subtitle("По умолчанию");
            w.form_icon
                .set_icon_name(Some("package-x-generic-symbolic"));
        }
    }
    w.form_error.set_label("");
    show_page(w, "edit", "Настройки приложения", true);
}

fn save_app(w: &Rc<Widgets>) {
    let name = w.form_name.text().trim().to_string();
    let args = w.form_args.text().trim().to_string();
    if name.is_empty() {
        w.form_error.set_label("Укажите название приложения");
        return;
    }
    let (editing_id, image, icon, install_dir) = {
        let mut st = w.state.borrow_mut();
        (
            st.editing_id.take(),
            st.new_image.take(),
            st.new_icon.take(),
            st.install_dir.clone(),
        )
    };
    if editing_id.is_none() && image.is_none() {
        w.form_error.set_label("Выберите AppImage");
        return;
    }

    let result = (|| -> anyhow::Result<()> {
        let mut entries = w.state.borrow().apps.clone();
        match editing_id {
            Some(id) => {
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    entry.name = name;
                    entry.args = args;
                    apps::update_files(&install_dir, entry, image.as_deref(), icon.as_deref())?;
                }
            }
            None => {
                let entry = apps::create(
                    &install_dir,
                    name,
                    icon.as_deref(),
                    image.as_ref().unwrap(),
                    args,
                )?;
                entries.push(entry);
            }
        }
        apps::save(&install_dir, &entries)?;
        w.state.borrow_mut().apps = entries;
        Ok(())
    })();

    match result {
        Ok(()) => {
            render_apps(w);
            show_page(w, "apps", "Мои приложения", false);
        }
        Err(e) => w.form_error.set_label(&format!("{e}")),
    }
}

fn confirm_delete(w: &Rc<Widgets>, id: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading("Удалить приложение?")
        .body("AppImage, иконка и все данные приложения будут удалены.")
        .build();
    dialog.add_responses(&[("cancel", "Отмена"), ("delete", "Удалить")]);
    dialog.set_default_response(Some("cancel"));
    let ww = w.clone();
    let id = id.to_string();
    dialog.choose(Some(&w.window), gio::Cancellable::NONE, move |response| {
        if response != "delete" {
            return;
        }
        let install_dir = ww.state.borrow().install_dir.clone();
        if let Err(e) = apps::remove(&install_dir, &id) {
            append_log(&ww.log, &format!("Не удалось удалить файлы: {e}"));
        }
        let mut entries = ww.state.borrow().apps.clone();
        entries.retain(|e| e.id != id);
        if let Err(e) = apps::save(&install_dir, &entries) {
            append_log(&ww.log, &format!("Не удалось сохранить реестр: {e}"));
        }
        ww.state.borrow_mut().apps = entries;
        render_apps(&ww);
    });
}

fn show_already_running(w: &Rc<Widgets>) {
    let w_keep = w.clone();
    w.window.present();
    let dialog = adw::AlertDialog::builder()
        .heading("Лаунчер уже запущен")
        .body("Открыт второй экземпляр. Оставить текущий лаунчер или закрыть его вместе с запущенными приложениями?")
        .build();
    dialog.add_responses(&[("ok", "Ок"), ("close", "Закрыть")]);
    dialog.set_default_response(Some("ok"));
    let window = w.window.clone();
    dialog.choose(Some(&w.window), gio::Cancellable::NONE, move |response| {
        if response == "close" {
            stop_sandbox(&w_keep);
            if let Some(app) = window.application() {
                app.quit();
            }
        }
    });
}

fn stop_sandbox(w: &Widgets) {
    let mut st = w.state.borrow_mut();
    st.sandbox.take();
    st.input.take();
    w.picture.set_paintable(None::<&gdk::Texture>);
}

fn handle_event(w: &Rc<Widgets>, ev: UiEvent) {
    match ev {
        UiEvent::SecondInstance => show_already_running(w),
        #[cfg(windows)]
        UiEvent::WslMissing => {
            let dialog = adw::AlertDialog::builder()
                .heading("Нужна WSL2")
                .body(
                    "Для запуска AppImage нужен Linux. Нажмите «Установить WSL2» — \
                       откроется установка с правами администратора. После перезагрузки \
                       запустите лаунчер снова.",
                )
                .build();
            dialog.add_responses(&[("cancel", "Отмена"), ("install", "Установить WSL2")]);
            dialog.set_default_response(Some("install"));
            let ww = w.clone();
            dialog.choose(Some(&w.window), gio::Cancellable::NONE, move |response| {
                if response == "install" {
                    if let Err(e) = wsl::install_wsl() {
                        append_log(&ww.log, &format!("Не удалось установить WSL2: {e}"));
                    }
                }
            });
        }
        #[cfg(not(windows))]
        UiEvent::WslMissing => {}
        #[cfg(windows)]
        UiEvent::UpdateAvailable {
            version,
            notes,
            url,
        } => {
            if w.state.borrow().update_offered {
                return;
            }
            w.state.borrow_mut().update_offered = true;
            w.settings_version.set_subtitle(&format!(
                "{} → {}",
                env!("CARGO_PKG_VERSION"),
                version
            ));
            let body = if notes.trim().is_empty() {
                format!("Версия {version} готова к установке.")
            } else {
                notes.chars().take(400).collect()
            };
            let dialog = adw::AlertDialog::builder()
                .heading(format!("Доступно обновление {version}"))
                .body(&body)
                .build();
            dialog.add_responses(&[
                ("later", "Позже"),
                ("open", "Страница релиза"),
                ("download", "Скачать и установить"),
            ]);
            dialog.set_default_response(Some("download"));
            let ww = w.clone();
            dialog.choose(
                Some(&w.window),
                gio::Cancellable::NONE,
                move |response| match response.as_str() {
                    "download" => {
                        let tx = ww.tx.clone();
                        let tag = version.clone();
                        thread::spawn(move || {
                            let dir = match updater::install_root() {
                                Ok(d) => d,
                                Err(e) => {
                                    let _ = tx.send(UiEvent::Error(format!("{e:#}")));
                                    return;
                                }
                            };
                            let updates = dir.join("updates");
                            if let Err(e) = std::fs::create_dir_all(&updates) {
                                let _ = tx.send(UiEvent::Error(format!("{e:#}")));
                                return;
                            }
                            let zip = updates.join(format!("alpine-launcher-{tag}.zip"));
                            match updater::download(&url, &zip, &tx) {
                                Ok(()) => {
                                    // После установки не предлагаем ту же версию снова,
                                    // даже если inside-версия бинарника не совпадает с тегом.
                                    let mut saved = settings::load(&dir);
                                    saved.skipped_version = Some(tag.clone());
                                    let _ = settings::save(&dir, &saved);
                                    let _ = tx.send(UiEvent::UpdateReady { zip });
                                }
                                Err(e) => {
                                    let _ = tx.send(UiEvent::Error(format!(
                                        "Не удалось скачать обновление: {e}"
                                    )));
                                }
                            }
                        });
                    }
                    "open" => {
                        let _ = gio::AppInfo::launch_default_for_uri(
                            "https://github.com/ShadowFlowey/smol-runner-windowsport/releases/",
                            gio::AppLaunchContext::NONE,
                        );
                    }
                    "later" => {
                        let mut state = ww.state.borrow_mut();
                        state.settings.skipped_version = Some(version.clone());
                        if let Err(e) = settings::save(&state.install_dir, &state.settings) {
                            log::warn!("не удалось сохранить настройки: {e}");
                        }
                    }
                    _ => {}
                },
            );
        }
        #[cfg(windows)]
        UiEvent::UpdateReady { zip } => {
            let dialog = adw::AlertDialog::builder()
                .heading("Обновление скачано")
                .body("Лаунчер перезапустится и установит новую версию автоматически.")
                .build();
            dialog.add_responses(&[
                ("cancel", "Отмена"),
                ("restart", "Обновить и перезапустить"),
            ]);
            dialog.set_default_response(Some("restart"));
            let ww = w.clone();
            dialog.choose(Some(&w.window), gio::Cancellable::NONE, move |response| {
                if response != "restart" {
                    return;
                }
                if let Err(e) = updater::install(&zip, &ww.tx) {
                    append_log(&ww.log, &format!("Ошибка обновления: {e}"));
                    return;
                }
                if let Some(app) = ww.window.application() {
                    app.quit();
                }
            });
        }
        #[cfg(not(windows))]
        UiEvent::UpdateAvailable { .. } => {}
        #[cfg(not(windows))]
        UiEvent::UpdateReady { .. } => {}
        UiEvent::Bootstrapped => show_page(w, "apps", "Мои приложения", false),
        UiEvent::Status(s) => {
            w.progress_status.set_label(&s);
            w.progress_status.remove_css_class("error");
            append_log(&w.log, &s);
        }
        UiEvent::Log(s) => append_log(&w.log, &s),
        // Consumed by the WSL session worker before it sends `Started`.
        UiEvent::Ready => {}
        UiEvent::Progress(f) => {
            if f < 0.0 {
                w.progress_bar.pulse();
            } else {
                w.progress_bar.set_fraction(f.clamp(0.0, 1.0));
            }
        }
        UiEvent::Frame {
            width,
            height,
            rgba,
        } => {
            let bytes = glib::Bytes::from_owned(rgba);
            let texture = gdk::MemoryTexture::new(
                width as i32,
                height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                (width as usize) * 4,
            );
            w.picture.set_paintable(Some(&texture));
            if w.stack.visible_child_name().as_deref() != Some("app") {
                show_page(w, "app", "Приложение работает", true);
            }
        }
        UiEvent::Started { handle, input } => {
            let mut st = w.state.borrow_mut();
            st.sandbox = Some(handle);
            st.input = Some(input);
            show_page(w, "app", "Приложение работает", true);
        }
        UiEvent::Exited(code) => {
            stop_sandbox(w);
            append_log(&w.log, &format!("Песочница завершилась (код {code})"));
            if w.stack.visible_child_name().as_deref() == Some("app") {
                show_page(w, "apps", "Мои приложения", false);
            }
        }
        UiEvent::Error(e) => {
            append_log(&w.log, &format!("Ошибка: {e}"));
            w.progress_status.set_label(&format!("Ошибка: {e}"));
            w.progress_status.add_css_class("error");
            w.spinner.stop();
            w.progress_bar.set_fraction(0.0);
            show_page(w, "progress", "Не получилось", true);
        }
    }
}

fn start_session(w: &Rc<Widgets>, id: &str) {
    let entry = w.state.borrow().apps.iter().find(|e| e.id == id).cloned();
    let entry = match entry {
        Some(e) => e,
        None => return,
    };
    stop_sandbox(w);
    let install_dir = w.state.borrow().install_dir.clone();

    w.progress_status.set_label("Начинаем…");
    w.progress_status.remove_css_class("error");
    w.progress_bar.set_fraction(0.0);
    show_page(w, "progress", "Готовим песочницу", true);

    let tx = w.tx.clone();
    thread::spawn(move || {
        if let Err(e) = run_sandbox(&install_dir, &entry, &tx) {
            let _ = tx.send(UiEvent::Error(format!("{e:#}")));
        }
    });
}

#[cfg(unix)]
fn run_sandbox(install_dir: &Path, entry: &AppEntry, tx: &Sender<UiEvent>) -> anyhow::Result<()> {
    let rootfs = config::rootfs_path(install_dir);
    Provisioner::new(rootfs.clone(), tx.clone()).ensure()?;
    let (guest_exec, exec_rel) = provision::prepare_app(install_dir, entry, tx)?;

    // Запоминаем найденный исполняемый файл, чтобы не искать его каждый раз.
    let mut entries = apps::load(install_dir);
    if let Some(e) = entries.iter_mut().find(|e| e.id == entry.id) {
        e.exec_rel = Some(exec_rel);
    }
    let _ = apps::save(install_dir, &entries);

    let app_dir = apps::app_dir(install_dir, &entry.id);
    let data_dir = app_dir.join("data");
    let mounts = sandbox::AppMounts {
        app_dir: &app_dir,
        data_dir: &data_dir,
    };
    let bridge = sandbox::make_socket_bridge()?;
    let extra_args: Vec<String> = entry.args.split_whitespace().map(String::from).collect();
    let handle = sandbox::launch(
        &rootfs,
        &guest_exec,
        &extra_args,
        &mounts,
        &bridge,
        tx.clone(),
    )?;

    let _ = tx.send(UiEvent::Status("Подключаем дисплей…".into()));
    let socket = bridge.socket.to_string_lossy().into_owned();
    let mut client = vnc::VncClient::connect(&socket)?;
    let input = client.input();
    let _ = tx.send(UiEvent::Started { handle, input });

    loop {
        match client.next_frame() {
            Ok((width, height, rgba)) => {
                let _ = tx.send(UiEvent::Frame {
                    width,
                    height,
                    rgba,
                });
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Log(format!("Дисплей отключился: {e}")));
                break;
            }
        }
    }
    Ok(())
}

/// Читает stdout бэкенда, содержащий только бинарные RFB-кадры
/// (0x00 + u32 BE + данные). JSON-события идут отдельно через stderr.
#[cfg(windows)]
fn pump_backend_stdout(mut stdout: impl Read, rfb_tx: Sender<Vec<u8>>) {
    let mut tag = [0u8; 1];
    loop {
        if stdout.read_exact(&mut tag).is_err() {
            break;
        }
        if tag[0] != 0 {
            log::warn!("unknown byte in RFB bridge stream: {}", tag[0]);
            break;
        }
        let mut len = [0u8; 4];
        if stdout.read_exact(&mut len).is_err() {
            break;
        }
        let size = u32::from_be_bytes(len) as usize;
        if size == 0 || size > 16 * 1024 * 1024 {
            log::warn!("invalid RFB bridge frame size: {size}");
            break;
        }
        let mut payload = vec![0u8; size];
        if stdout.read_exact(&mut payload).is_err() {
            break;
        }
        let _ = rfb_tx.send(payload);
    }
}

/// Принимает локальное подключение RFB-клиента и мостит его с каналом кадров
/// и stdin процесса wsl.exe.
#[cfg(windows)]
fn bridge_local_tcp(
    listener: TcpListener,
    rfb_rx: mpsc::Receiver<Vec<u8>>,
    stdin: Arc<std::sync::Mutex<std::process::ChildStdin>>,
) {
    use std::io::Write;

    let (tcp, _) = match listener.accept() {
        Ok(pair) => pair,
        Err(_) => return,
    };
    let mut writer = match tcp.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut reader = tcp;
    let stdin_read = stdin.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut input = stdin_read.lock().unwrap();
                    let sent = input
                        .write_all(&[0])
                        .and_then(|_| input.write_all(&(n as u32).to_be_bytes()))
                        .and_then(|_| input.write_all(&buf[..n]))
                        .and_then(|_| input.flush());
                    if sent.is_err() {
                        break;
                    }
                }
            }
        }
    });
    for payload in rfb_rx {
        if writer.write_all(&payload).is_err() {
            break;
        }
        let _ = writer.flush();
    }
    let _ = writer.shutdown(Shutdown::Both);
}

/// Windows path: RFB идёт через stdin/stdout wsl.exe, сетевые порты не нужны.
#[cfg(windows)]
fn run_sandbox(install_dir: &Path, entry: &AppEntry, tx: &Sender<UiEvent>) -> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::sync::{Arc, Mutex};

    wsl::check_backend()?;
    let wsl_dir = wsl::data_dir()?;
    let image = wsl::to_wsl_path(&apps::appimage_path(install_dir, entry))?;
    // Параметры портов остаются в протоколе для совместимости со старым бэкендом.
    let placeholder_port = wsl::free_port()?.to_string();

    let extra_args: Vec<String> = entry.args.split_whitespace().map(String::from).collect();
    let mut args: Vec<String> = vec![
        "run".into(),
        wsl_dir,
        entry.id.clone(),
        image,
        entry.exec_rel.clone().unwrap_or_default(),
        placeholder_port.clone(),
        placeholder_port,
    ];
    args.extend(extra_args);

    let mut child = wsl::spawn_backend(&args)?;
    let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
    let (local_tx, local_rx) = mpsc::channel::<UiEvent>();
    if let Some(stderr) = child.stderr.take() {
        let tx2 = tx.clone();
        let local_tx2 = local_tx.clone();
        thread::spawn(move || {
            let mut terminal_event_seen = false;
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(event) = parse_backend_line(&line) {
                    if let Some(local) = duplicate_event(&event) {
                        let _ = local_tx2.send(local);
                    }
                    terminal_event_seen |= matches!(event, UiEvent::Exited(_) | UiEvent::Error(_));
                    let _ = tx2.send(event);
                } else {
                    let _ = tx2.send(UiEvent::Log(format!("[wsl] {line}")));
                }
            }
            if !terminal_event_seen {
                let message = "WSL-бэкенд завершился без итогового события".to_string();
                let _ = local_tx2.send(UiEvent::Error(message.clone()));
                let _ = tx2.send(UiEvent::Error(message));
            }
        });
    }
    let stdout = child.stdout.take().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let local_port = listener.local_addr()?.port();
    let (rfb_tx, rfb_rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || pump_backend_stdout(stdout, rfb_tx));
    let stdin_tcp = stdin.clone();
    thread::spawn(move || bridge_local_tcp(listener, rfb_rx, stdin_tcp));

    let mut child = Some(child);
    let mut attached = false;
    for event in local_rx {
        match event {
            UiEvent::Ready if !attached => {
                if let Some(process) = child.take() {
                    let _ = tx.send(UiEvent::Status("Подключаем дисплей…".into()));
                    let mut client =
                        match vnc::VncClient::connect(&format!("127.0.0.1:{local_port}")) {
                            Ok(client) => client,
                            Err(error) => {
                                let mut handle =
                                    sandbox::SandboxHandle::from_child(process, stdin.clone());
                                handle.stop();
                                return Err(error);
                            }
                        };
                    let input = client.input();
                    let _ = tx.send(UiEvent::Started {
                        handle: sandbox::SandboxHandle::from_child(process, stdin.clone()),
                        input,
                    });
                    attached = true;
                    loop {
                        match client.next_frame() {
                            Ok((width, height, rgba)) => {
                                let _ = tx.send(UiEvent::Frame {
                                    width,
                                    height,
                                    rgba,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(UiEvent::Log(format!("Дисплей отключился: {e}")));
                                break;
                            }
                        }
                    }
                }
            }
            UiEvent::Exited(_) | UiEvent::Error(_) => break,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(unix)]
fn make_test_entry(install_dir: &Path, source: &Path) -> anyhow::Result<AppEntry> {
    let dir = apps::app_dir(install_dir, "test-run");
    fs::create_dir_all(&dir)?;
    fs::copy(source, dir.join("appimage"))?;
    fs::set_permissions(dir.join("appimage"), fs::Permissions::from_mode(0o755))?;
    Ok(AppEntry {
        id: "test-run".to_string(),
        name: "test".to_string(),
        icon: None,
        args: String::new(),
        exec_rel: None,
    })
}
