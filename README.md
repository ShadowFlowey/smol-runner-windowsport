# Alpine Launcher

GTK-приложение на Rust (виджеты libadwaita) — «обёртка» над Alpine Linux для
безопасного запуска `.appimage` файлов. Приложения добавляются один раз в
реестр и затем запускаются **одним кликом**; Alpine и glibc настраиваются
автоматически. Для AppImage устанавливается glibc, а для графических приложений
создаётся отдельный D-Bus-сеанс.

Работает на **Linux** (нативно) и на **Windows 10/11** (через WSL2).

```
┌─ Страница «Мои приложения» ────────┐  ┌─ «Подготовка» ─────┐  ┌─ «Приложение» ─────┐
│ Мои приложения                     │  │ ⏳ Готовим…        │  │ VNC-дисплей        │
│ [Добавить приложение]              │→ │ статус + прогресс  │→ │ [Лог] [Остановить] │
│ ┌ Tor Browser        [✎] [🗑] ┐   │  │ [Подробности]      │  │                    │
│ └ Моё приложение     [✎] [🗑] ┘   │  │ [Отмена]           │  │                    │
│ Хранилище: ~/.local/share/...      │  │                    │  │                    │
└────────────────────────────────────┘  └────────────────────┘  └────────────────────┘
```

## Как это работает

### Linux

GUI напрямую вызывает `Provisioner` и `bubblewrap`: Alpine загружается в
`~/.local/share/alpine-launcher`, AppImage распаковывается в кэш, а приложение
стартует в изолированном пространстве имён. VNC-сокет монтируется в песочницу
и читается встроенным RFB-клиентом.

### Windows (WSL2)

AppImage — это Linux-исполняемый формат, поэтому на Windows GUI работает
нативно, а вся Linux-часть вынесена в **бэкенд внутри WSL2**. Бэкенд — это
небольшой bash-скрипт, встроенный в exe и устанавливаемый автоматически:

```
 Windows                              WSL2 (Debian/Ubuntu)
 ┌──────────────────────────┐         ┌──────────────────────────────────┐
 │ GTK4/libadwaita GUI      │         │ alpine-launcher-backend.sh      │
 │ apps.json, иконки,       │  wsl.exe│  ├ Provisioner (Alpine, apk)     │
 │ копии AppImage           ├────────►│  ├ bwrap --unshare-all           │
 │ RFB-клиент (локальный    │ stdin/  │  ├ Xvfb + x11vnc + twm           │
 │ TCP внутри процесса)     │ stdout  │  └ rfb-bridge → Unix socket VNC  │
 └──────────────────────────┘◄────────┴──────────────────────────────────┘
```

При первом запуске GUI сам проверяет WSL2, доустанавливает `bubblewrap`/`socat`
и записывает в WSL два встроенных файла: bash-бэкенд и крошечный статичный
`alpine-launcher-rfb-bridge`. Ошибки с WSL-портами больше невозможны: RFB и
команда останова идут **через stdin/stdout процесса `wsl.exe`** с бинарным
фреймингом (`0x00 + u32 BE + данные`). JSON-события идут через stderr,
отдельно от бинарного потока RFB, чтобы параллельные записи не повреждали
кадры дисплея. В GUI локальный TCP-слушатель на
`127.0.0.1:<случайный порт>` нужен только как внутренний адаптер для
RFB-клиента — наружу он не выходит. `bwrap` завершается корректно по команде
`0x01 + "stop"`, переданной тем же каналом.

## Почему контейнер (bubblewrap), а не ВМ

* не нужен образ диска на десятки ГБ — minirootfs Alpine ~3 МБ (итоговая
  установка с X-сервером — порядка 300 МБ);
* работает без root через user namespaces;
* `bwrap --unshare-all` отключает все пространства имён: mount, PID, IPC,
  UTS, network, user, cgroup, time;
* в песочницу не монтируется ничего лишнего: только rootfs, `/proc`, `/dev`,
  tmpfs `/tmp`, **папка самого приложения**, его папка данных и Unix-сокет VNC;
* хостовые `DISPLAY`/`WAYLAND_DISPLAY` принудительно очищаются, сети нет.

Ограничение: ядро общее с хостом (в случае WSL2 — ядро WSL). Это надёжная
изоляция файлов/дисплея/сети, но не защита от эксплойтов ядра — для
абсолютной изоляции нужна ВМ.

## Куда сохраняются данные

### Linux

Всё хранится в выбранной папке установки (по умолчанию
`~/.local/share/alpine-launcher`), рядом с rootfs:

```
~/.local/share/alpine-launcher/
├── alpine-rootfs/                 Alpine Linux (gcompat, Xvfb, twm, x11vnc…)
├── apps.json                      реестр приложений (названия, иконки, аргументы)
└── apps/
    └── <id>/
        ├── appimage               копия AppImage
        ├── icon.png               иконка (если выбрана)
        ├── squashfs-root/         распакованный AppImage (кэш)
        └── data/                  данные приложения → монтируется в /home/user
```

### Windows

Реестр, иконки и копии AppImage лежат в `%LOCALAPPDATA%\alpine-launcher`.
Тяжёлое состояние (rootfs, `squashfs-root`, `data/`) живёт **внутри WSL2** в
`~/.local/share/alpine-launcher`. Это сделано намеренно: на Windows-файловой
системе (`/mnt/c`) не работают unix-права и symlinks, без которых Alpine не
установится.

Данные **не исчезают** между запусками. Переустановка Alpine (удаление
`alpine-rootfs`) не трогает `apps.json` и `apps/`.

## Что установлено внутри Alpine

| Пакет          | Зачем                                                      |
|----------------|------------------------------------------------------------|
| `glibc`        | настоящий загрузчик и libc для современных glibc-AppImage     |
| `gcompat`      | совместимость с musl для системных инструментов Alpine         |
| `dbus`         | приватная шина D-Bus для приложений, ожидающих сеанс рабочего стола |
| `xvfb`         | приватный виртуальный X-сервер                              |
| `x11vnc`       | отдаёт приватный дисплей по RFB                             |
| `socat`        | мост из изолированной сети в Unix-сокет хоста               |
| `twm`          | минимальный window manager                                  |
| `bash`         | многие AppRun-скрипты требуют `/bin/bash`                    |
| `ttf-freefont` | базовые шрифты                                              |

## Установка и сборка

### Linux

Нужны: Rust ≥ 1.92, GTK 4 ≥ 4.10, libadwaita ≥ 1.10, `pkg-config`, `bwrap`.

```bash
sudo apt install libgtk-4-dev libadwaita-1-dev bubblewrap pkg-config  # Debian/Ubuntu
sudo dnf install gtk4-devel libadwaita-devel bubblewrap pkg-config    # Fedora
cargo build --release
./target/release/alpine-launcher
```

### Windows (сборка — одна команда, дальше только кнопки в GUI)

**Сборка прямо на Linux** (рекомендуется — MSYS2 не нужен вообще):

```bash
./scripts/cross-build-linux.sh
```

Скрипт скачивает MSYS2-пакеты (это просто архивы с Windows-сборками GTK4 /
libadwaita: DLL, `.dll.a`, заголовки, темы иконок), распаковывает их в локальный
sysroot и кросскомпилирует exe через `x86_64-w64-mingw32-gcc` + Rust-таргет
`x86_64-pc-windows-gnu`. Результат — готовая переносимая папка:

```
dist/alpine-launcher/          ~77 МБ (архив alpine-launcher.zip ~29 МБ)
├── bin/alpine-launcher.exe   + 62 нужные DLL GTK/libadwaita
├── lib/gdk-pixbuf-2.0/       загрузчики изображений
└── share/{icons,glib-2.0}    иконки и схемы GSettings
```

DLL-зависимости вычисляются по графу импортов exe — лишние библиотеки в папку
не попадают. Для переноса достаточно одного `dist/alpine-launcher.zip`.

Нужны: `curl`, `zstd`, `python3`, `x86_64-w64-mingw32-gcc`, Rust. Скрипт сам
добавит таргет и повторит сборку при изменении окружения.

**Альтернатива — сборка на Windows через MSYS2:** один раз в консоли
**MSYS2 UCRT64**:
```bash
pacman -Syu
pacman -S --needed mingw-w64-ucrt-x86_64-gtk4 \
                   mingw-w64-ucrt-x86_64-libadwaita \
                   mingw-w64-ucrt-x86_64-adwaita-icon-theme \
                   mingw-w64-ucrt-x86_64-pkgconf \
                   mingw-w64-ucrt-x86_64-gcc
```
затем `.\scripts\build-windows.ps1`.

После сборки перенесите `dist\alpine-launcher.zip` на компьютер с WSL2,
распакуйте и запустите `bin\alpine-launcher.exe`. Отдельно ставить MSYS2 или
распаковывать папку по частям не нужно — архив самодостаточен.

**При первом запуске лаунчер всё делает сам** (прогресс виден в интерфейсе):

* если WSL2 нет — показывает кнопку **«Установить WSL2»** (установка с
  правами администратора прямо из окна лаунчера);
* через `wsl -u root apt-get` ставит `bubblewrap`, `socat`, `curl`, `tar`;
* записывает встроенный bash-бэкенд в `~/.local/bin/alpine-launcher-backend.sh`.
* устанавливает подписанный glibc runtime в Alpine; это обновление также
  применяется к уже созданным rootfs.

Никаких команд вручную вводить не нужно: добавление AppImage и запуск —
обычные кнопки в окне. Rust и musl внутри WSL не требуются.

> Требования: WSL2 (не WSL1) и Debian/Ubuntu-дистрибутив. `localhostForwarding`
> и фаервол Windows больше не имеют значения — сетевых портов между Windows и
> WSL лаунчер не использует. User namespaces лаунчер включает самостоятельно.

## Использование

**Добавить:** «Добавить приложение» → выберите `.appimage` (название подставится
автоматически), при желании иконку (PNG/SVG/JPG/WebP) и аргументы → «Сохранить».

**Запустить:** клик по строке приложения. Alpine установится при первом запуске,
дальше приложение стартует сразу. Внизу страницы показано, где лежит хранилище.

**Настроить:** кнопка карандаша в строке — можно поменять название, иконку,
заменить AppImage (распакованная копия при этом обновится) и аргументы.

**Удалить:** кнопка корзины → подтверждение. Удаляются AppImage, иконка, кэш и
**все данные** этого приложения.

Ошибки показываются на странице подготовки; «Назад» возвращает к списку.

## Несколько экземпляров

Лаунчер один на пользователя. При повторном запуске второй процесс быстро
завершается и посылает сигнал первому через TCP-сокет на `127.0.0.1:47621`
(Unix-сокеты на Windows недоступны). В первом окне появляется диалог
**«Лаунчер уже запущен»**:

* **Ок** — оставить лаунчер запущенным;
* **Закрыть** — остановить все запущенные песочницы и выйти из лаунчера.

## Автообновление (Windows)

Лаунчер раз в **10 секунд** опрашивает
`https://api.github.com/repos/ShadowFlowey/smol-runner-windowsport/releases/latest`
(без хардкода версий — берётся `tag_name` последнего релиза). Если он численно
новее текущей версии из `Cargo.toml`, появляется диалог с три кнопками:

* **Позже** — больше не беспокоить в этой сессии;
* **Страница релиза** — открыть список релизов в браузере;
* **Скачать и установить** — скачать `alpine-launcher.zip` из assets релиза,
  показать подтверждение и перезапуститься.

Установку делает встроенный PowerShell-хелпер: он ждёт выхода лаунчера,
распаковывает архив в `update-stage`, меняет папки `bin/lib/share`, удаляет
временные файлы и запускает обновлённый exe. Всё происходит без участия
пользователя после одного нажатия.

Отключить проверку можно в **Настройки → Проверять обновления** (кнопка
шестерёнки в шапке); состояние хранится в `settings.json` рядом с реестром.
Там же есть «Проверить сейчас» и текущая версия.

Чтобы не спамить GitHub API, используется `ETag` (304 → пропуск) и откат на
5 минут при 403/429. Диалог обновления показывается не более одного раза
за сессию.

## Диагностика

```bash
# подготовить Alpine без GUI (Linux или Windows через WSL)
./target/debug/alpine-launcher --provision /tmp/alpine-test
alpine-launcher.exe --provision    # Windows: всегда ~/.local/share/alpine-launcher в WSL

# полный прогон: AppImage → bwrap → VNC → первый кадр
./target/debug/alpine-launcher --run-test /tmp/alpine-test ./my.AppImage

# проверить RFB-клиент против уже существующего сокета / TCP-порта
./target/debug/alpine-launcher --vnc-test /tmp/.../vnc.sock
alpine-launcher.exe --vnc-test 127.0.0.1:5900

# встроенный бэкенд (внутри WSL, устанавливается лаунчером сам)
~/.local/bin/alpine-launcher-backend.sh provision ~/.local/share/alpine-launcher
~/.local/bin/alpine-launcher-backend.sh stop <control-port>

# принудительный повтор настройки WSL из GUI
alpine-launcher.exe --install-backend
```

Логи: `RUST_LOG=debug ./target/debug/alpine-launcher`.

* **"are user namespaces enabled?"** — включите
  `sysctl kernel.unprivileged_userns_clone=1` (в WSL — см. выше).
* **apk не качает пакеты** — проверьте DNS и `/etc/apk/repositories` в rootfs.
* **на Windows «бэкенд не найден»** — перезапустите лаунчер (настройка
  повторится) или выполните `alpine-launcher.exe --install-backend`.
* **VNC не подключается** — в логе должно быть `VNC-мост запущен через
  stdin/stdout (без TCP/localhost)`. Если мост не стартовал, проверьте, что
  `~/.local/bin/alpine-launcher-rfb-bridge` есть в WSL и исполняемый.
* **не открывается выбор файла** — на Windows используется нативный Win32
  диалог (`comdlg32.dll`), а не GTK FileDialog; в бандле обязательны
  `share/glib-2.0/schemas/gschemas.compiled` (скрипт собирает его через wine).

## Структура

```
src/
  main.rs       — GTK UI (4 страницы), события, запуск сеанса (Linux + Windows)
  lib.rs        — общая библиотека
  apps.rs       — реестр приложений, копирование/удаление файлов
  config.rs     — пути, константы, IPC-порт
  provision.rs  — Alpine, apk, распаковка AppImage (Linux/WSL)
  sandbox.rs    — bwrap + монтирования, управление процессом (Linux/WSL)
  vnc.rs        — минимальный RFB-клиент (Unix-сокет или локальный TCP)
  wsl.rs        — wsl.exe, авто-установка бэкенда, порты, env (Windows)
  protocol.rs   — JSON-протокол GUI ↔ бэкенд
  updater.rs    — проверка GitHub releases, скачивание и установка
  settings.rs   — settings.json и переключатель автопроверки
  backend.rs    — альтернативный Rust-бэкенд Linux (для CLI/разработки)
  event.rs      — сообщения из потоков в главный цикл GTK
assets/
  backend.sh                  — встроенный bash-бэкенд для WSL2 (без Rust)
  alpine-launcher-rfb-bridge  — статичный musl-хелпер (RFB через stdin/stdout)
  update-windows.ps1          — встроенный помощник установки обновления
scripts/
  cross-build-linux.sh — сборка Windows-exe целиком на Linux (без MSYS2)
  build-windows.ps1    — альтернативная сборка на Windows через MSYS2
  package-windows.sh   — упаковка DLL/GTK-данных в dist/alpine-launcher
```
