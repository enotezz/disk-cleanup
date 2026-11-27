# Disk usage TUI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Один бинарник на Rust показывает размеры файлов и директорий в небольшом TUI и не удаляет ничего.

**Architecture:** Чистые функции считают блоки, применяют исключения и обходят одну директорию. `App` держит стек, кэш и курсор. Один поток измеряет директории и шлёт результаты в интерфейс. `ratatui` только рисует уже посчитанные строки.

**Tech Stack:** Rust stable, edition 2024, `clap` 4 (`derive`), `ratatui` 0.29, `crossterm` 0.28. Обход на `std::fs`. Канал `std::sync::mpsc`. Один рабочий поток, без async.

**Spec:** `docs/superpowers/specs/2026-11-27-disk-usage-tui-design.md`

## Global Constraints

- Удаления нет. Содержимое файлов не читается. `cleanup.sh` не меняется и не вызывается.
- Размер — `metadata.blocks() * 512` (`std::os::unix::fs::MetadataExt`).
- Символические ссылки не обходятся. Чужое устройство не обходится (`du -x`): в сумму входит только собственный размер этой записи.
- В одном `measure` пара `(device, inode)` добавляется один раз. Строка файла показывает полный `allocated_bytes`. Шапка — это `measure` текущей директории, не сумма строк.
- Исключённая директория не входит в сумму. Частичный результат и результат отмены в кэш не пишутся. Ключ кэша — `(путь, device)`.
- `--exclude` добавляет правила. Имя `secrets` действует всегда.
- Значение исключения без разделителя — имя директории на любой глубине. Со слэшем — путь: абсолютный сравнивается как есть, относительный как `root.join(value)` для каждого корня.
- Исключение применяется только к директориям.
- `HOME` пустой или отсутствует — ошибка до открытия интерфейса. Тильда не раскрывается.
- Несколько `--root` дают искусственный верх без суммарного размера. Один `--root` открывается сразу внутри.
- Первый кадр содержит имена до окончания рекурсивного подсчёта.
- Выход ставит отмену, и обход останавливается между записями.
- Зависимости только `clap`, `ratatui` 0.29 и `crossterm` 0.28. Версия `ratatui` 0.29, потому что бэкенд лежит в `ratatui::backend::CrosstermBackend`.
- `origin` — `https://github.com/enotezz/disk-cleanup.git`. На GitHub не пушить.
- Курсор после пересортировки остаётся на том же пути.

## File Structure

- `src/size.rs` — блоки и текст размера.
- `src/exclude.rs` — разбор правила и проверка директории.
- `src/cli.rs` — `Args` из argv.
- `src/scan.rs` — список детей и рекурсивное измерение.
- `src/model.rs` — `App`, навигация, сортировка, кэш.
- `src/ui.rs` — строки экрана, клавиши, кадр `ratatui`.
- `src/main.rs` — разбор аргументов, поток, цикл событий.
- `cleanup.sh` — уже есть, не трогать.
- `README.md` — как запускать.

Файлы `src/*.rs` подключаются из `main.rs` через `mod`. Отдельной библиотеки нет: тесты живут в `#[cfg(test)]` того файла, который проверяют.

## Review Focus

- Нечитаемый каталог внутри `~/Library` не закрывает интерфейс. Родитель становится `partial`, соседи остаются в списке.
- Директория `secrets` на любой глубине видна строкой и не измеряется. Файл `secrets` измеряется.
- Ссылка на директорию, в том числе ссылка на родителя, не обходится.
- Запись с другим `device`, чем у корня сканирования, не обходится.
- Два жёстких линка на один файл в одной директории: обе строки полные, итог директории считает inode один раз.
- `q` во время долгого обхода ставит отмену, и `measure` возвращается, не дойдя до конца дерева.

---

### Task 1: Каркас и размер в блоках

**Files:**
- Create: `Cargo.toml`
- Create: `src/main.rs`
- Create: `src/size.rs`
- Test: `src/size.rs`

**Interfaces:**
- Consumes: ничего
- Produces: `pub fn allocated_bytes(meta: &std::fs::Metadata) -> u64`, `pub fn format_bytes(bytes: u64) -> String`. `0` → `0B`, `1023` → `1023B`, `1024` → `1.0KB`, `1536` → `1.5KB`, `1024 * 1024` → `1.0MB`, дальше `GB` и `TB` той же схемой, база 1024.

- [ ] **Step 1: Поставить Rust, если `cargo` нет в `PATH`**

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
. "$HOME/.cargo/env"
rustc --version
```

Ожидание: печатается версия stable.

- [ ] **Step 2: Инициализировать бинарник в текущем каталоге**

`cargo init --name disk-cleanup` здесь, не `cargo new`: в каталоге уже лежит `cleanup.sh`. В `Cargo.toml` выставить `edition = "2024"`. Зависимости пока не добавлять. `src/main.rs` оставить пустым `fn main() {}`, чтобы тесты размера компилировались отдельно.

- [ ] **Step 3: Написать падающий тест**

В `src/size.rs` в `#[cfg(test)]`:

```rust
#[test]
fn format_bytes_uses_1024_and_one_decimal() {
    assert_eq!(format_bytes(0), "0B");
    assert_eq!(format_bytes(1023), "1023B");
    assert_eq!(format_bytes(1024), "1.0KB");
    assert_eq!(format_bytes(1536), "1.5KB");
    assert_eq!(format_bytes(1024 * 1024), "1.0MB");
    assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0GB");
}

#[test]
fn allocated_bytes_matches_blocks_times_512() {
    let dir = std::env::temp_dir().join(format!("disk-cleanup-size-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a");
    std::fs::write(&file, vec![1u8; 4096]).unwrap();
    let meta = std::fs::metadata(&file).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(allocated_bytes(&meta), meta.blocks() * 512);
    std::fs::remove_dir_all(&dir).unwrap();
}
```

Подключить модуль из `main.rs`: `mod size;`

- [ ] **Step 4: Убедиться, что тест не компилируется**

Run: `cargo test --bin disk-cleanup format_bytes_uses_1024_and_one_decimal`

Expected: ошибка компиляции, `format_bytes` не найден.

- [ ] **Step 5: Реализовать функции в `src/size.rs`**

`allocated_bytes` возвращает `meta.blocks() * 512`. `format_bytes` делит на 1024, пока значение не меньше 1024 и единицы не кончились. На байтах формат без дроби, иначе один знак после точки и суффикс `B`, `KB`, `MB`, `GB`, `TB`.

- [ ] **Step 6: Убедиться, что тесты проходят**

Run: `cargo test --bin disk-cleanup --lib` не использовать: библиотеки нет. Run: `cargo test --bin disk-cleanup`

Expected: оба теста PASS.

- [ ] **Step 7: Commit**

```bash
git init
git remote add origin https://github.com/enotezz/disk-cleanup.git
git add Cargo.toml Cargo.lock src/main.rs src/size.rs cleanup.sh .gitignore docs/superpowers
git commit -m "feat: report allocated size in du blocks"
```

Если `git init` уже сделан к моменту задачи, не повторять его и не менять существующий `origin`.

---

### Task 2: Правила исключений

**Files:**
- Create: `src/exclude.rs`
- Modify: `src/main.rs`
- Test: `src/exclude.rs`

**Interfaces:**
- Consumes: ничего из Task 1
- Produces:

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exclude {
    Name(std::ffi::OsString),
    Path(std::path::PathBuf),
}

pub fn parse_exclude(value: &str) -> Result<Exclude, ()>;
pub fn directory_excluded(path: &std::path::Path, roots: &[std::path::PathBuf], rules: &[Exclude]) -> bool;
```

`parse_exclude("")` возвращает `Err(())`. Значение без разделителя — `Name`. Абсолютный путь и значение с разделителем — `Path` без каноникализации. `directory_excluded` истинно, когда имя записи совпало с `Name`, либо путь равен абсолютному `Path`, либо путь равен `root.join(relative)` для какого-то корня. Функция не смотрит, файл это или директория: это обязанность вызывающего.

- [ ] **Step 1: Написать падающие тесты**

```rust
#[test]
fn name_matches_any_depth_and_path_matches_once() {
    let roots = [PathBuf::from("/work")];
    let rules = vec![
        parse_exclude("secrets").unwrap(),
        parse_exclude("keep/out").unwrap(),
        parse_exclude("/work/only").unwrap(),
    ];
    assert!(directory_excluded(Path::new("/work/proj/secrets"), &roots, &rules));
    assert!(directory_excluded(Path::new("/work/keep/out"), &roots, &rules));
    assert!(!directory_excluded(Path::new("/other/keep/out"), &roots, &rules));
    assert!(directory_excluded(Path::new("/work/only"), &roots, &rules));
    assert!(!directory_excluded(Path::new("/work/also/only"), &roots, &rules));
    assert!(parse_exclude("").is_err());
}
```

- [ ] **Step 2: Запустить и увидеть ошибку компиляции**

Run: `cargo test --bin disk-cleanup name_matches_any_depth_and_path_matches_once`

Expected: FAIL, нет `parse_exclude`.

- [ ] **Step 3: Реализовать `parse_exclude` и `directory_excluded` в `src/exclude.rs`**

Разделитель определять через `std::path::MAIN_SEPARATOR`. Путь из аргумента не каноникализировать и не проверять на существование.

- [ ] **Step 4: Тест проходит**

Run: `cargo test --bin disk-cleanup name_matches_any_depth_and_path_matches_once`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/exclude.rs src/main.rs
git commit -m "feat: match directory excludes by name or path"
```

---

### Task 3: Аргументы запуска

**Files:**
- Modify: `Cargo.toml`
- Create: `src/cli.rs`
- Modify: `src/main.rs`
- Test: `src/cli.rs`

**Interfaces:**
- Consumes: `exclude::parse_exclude`, `Exclude`
- Produces:

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub roots: Vec<std::path::PathBuf>,
    pub excludes: Vec<crate::exclude::Exclude>,
}

impl Args {
    pub fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone;
}
```

Без `--root` берётся `$HOME`. Без `HOME` — ошибка clap-уровня или `clap::Error::raw`, текст содержит `HOME`. Каждый `--exclude` добавляется после `Exclude::Name("secrets")`. Повтор флага разрешён. Имя флагов: `--root`/`-r`, `--exclude`/`-e`.

- [ ] **Step 1: Добавить `clap` и написать падающие тесты**

`Cargo.toml`: `clap = { version = "4", features = ["derive"] }`.

```rust
static HOME_LOCK: Mutex<()> = Mutex::new(());

fn with_home<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
    let _guard = HOME_LOCK.lock().unwrap();
    let old = std::env::var_os("HOME");
    match value {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    let out = f();
    match old {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    out
}

#[test]
fn defaults_home_and_secrets_and_flags_append() {
    with_home(Some("/Users/repin"), || {
        let args = Args::try_parse_from(["disk-cleanup"]).unwrap();
        assert_eq!(args.roots, vec![PathBuf::from("/Users/repin")]);
        assert_eq!(args.excludes, vec![parse_exclude("secrets").unwrap()]);
    });

    let args = Args::try_parse_from([
        "disk-cleanup",
        "--root", "/work/a",
        "-r", "/work/b",
        "--exclude", "keep/out",
        "-e", "/tmp/skip",
    ]).unwrap();
    assert_eq!(args.roots, vec![PathBuf::from("/work/a"), PathBuf::from("/work/b")]);
    assert_eq!(args.excludes, vec![
        parse_exclude("secrets").unwrap(),
        parse_exclude("keep/out").unwrap(),
        parse_exclude("/tmp/skip").unwrap(),
    ]);
}

#[test]
fn missing_home_is_an_error() {
    with_home(None, || {
        let err = Args::try_parse_from(["disk-cleanup"]).unwrap_err();
        assert!(err.to_string().contains("HOME"));
    });
}

#[test]
fn empty_exclude_is_an_error() {
    let err = Args::try_parse_from(["disk-cleanup", "--root", "/work", "-e", ""]).unwrap_err();
    assert!(err.to_string().contains("exclude"));
}
```

- [ ] **Step 2: Запустить тесты**

Run: `cargo test --bin disk-cleanup -- defaults_home_and_secrets_and_flags_append missing_home_is_an_error empty_exclude_is_an_error`

Expected: FAIL, нет `Args`.

- [ ] **Step 3: Реализовать `Args::try_parse_from`**

Парсить через `clap::Parser` во внутреннюю структуру и собирать `Args` снаружи. Не раскрывать тильду. Пустой `--exclude` отклонять до `parse_exclude`.

- [ ] **Step 4: Тесты проходят**

Run: та же команда.

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock src/cli.rs src/main.rs
git commit -m "feat: parse roots and excludes from argv"
```

---

### Task 4: Обход одной директории

**Files:**
- Create: `src/scan.rs`
- Modify: `src/main.rs`
- Test: `src/scan.rs`

**Interfaces:**
- Consumes: `allocated_bytes`, `directory_excluded`, `Exclude`
- Produces:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Directory, File, Symlink }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Child {
    pub name: std::ffi::OsString,
    pub path: std::path::PathBuf,
    pub kind: Kind,
    pub excluded: bool,
    pub own_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measure {
    pub total_bytes: u64,
    pub partial: bool,
}

#[derive(Clone)]
pub struct ScanOptions {
    pub excludes: Vec<crate::exclude::Exclude>,
    pub roots: Vec<std::path::PathBuf>,
    pub device: u64,
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

pub fn list_children(dir: &std::path::Path, opts: &ScanOptions) -> std::io::Result<Vec<Child>>;
pub fn measure(dir: &std::path::Path, opts: &ScanOptions) -> Measure;
```

`list_children` не рекурсивен. Он использует `symlink_metadata`. Для директории, которую `directory_excluded` считает исключённой, `excluded` истинно и внутрь функция не смотрит. Ошибка чтения самой `dir` возвращается наверх. Ошибка `symlink_metadata` одной записи пропускает эту запись и не валит список.

`measure` при ошибке чтения или отмене возвращает уже накопленное и `partial: true`. Отмена проверяется перед каждой записью. Исключённые директории не добавляют ничего. Ссылка добавляет только свои блоки. Запись с `meta.dev() != opts.device` добавляет только свои блоки и не открывается. Обычная директория обходится. Жёсткие ссылки: `HashSet<(u64, u64)>` на один вызов `measure`.

- [ ] **Step 1: Написать падающие тесты на фикстурах во временном каталоге**

Каждый тест создаёт свой каталог и удаляет его в конце.

1. `measure_matches_du_sk`. Дерево с файлом и пустой поддиректорией. `measure.total_bytes / 1024` равен числу из `/usr/bin/du -sk` этого каталога. `partial` ложен.
2. `secrets_directory_is_skipped_and_secrets_file_is_counted`. Внутри `secrets/` лежит файл на 1 MiB, рядом файл с именем `secrets` на 1 MiB. `list_children` содержит директорию `secrets` с `excluded == true` и файл `secrets` с `excluded == false`. `measure` родителя меньше, чем `du -sk` родителя, и не включает файл из `secrets/`. Размер файла `secrets` входит.
3. `symlink_to_directory_is_not_followed`. Каталог с файлом и ссылка на него из родителя. `measure` родителя совпадает с `/usr/bin/du -sk` (du тоже не идёт по ссылке). Отдельная ссылка на `.` заканчивает `measure` с `partial == false`.
4. `other_device_is_a_leaf`. Вызов `measure` с `device`, который не равен `metadata.dev()` каталога. `total_bytes` равен `allocated_bytes` самой директории, вложенный файл не учтён.
5. `hard_links_count_once`. Два имени одного файла. Сумма `own_bytes` двух `Child` равна двум размерам файла. `measure.total_bytes` совпадает с `/usr/bin/du -sk`.
6. `unreadable_child_marks_parent_partial`. Поддиректория с правами `0o000`. `measure` родителя имеет `partial == true` и не возвращает ошибку. В `defer` вернуть права `0o755` и удалить каталог. Тест запускать не от root.
7. `cancel_stops_between_entries`. Каталог с поддиректорией. `cancel` уже `true` до вызова. `measure` возвращает `partial == true` и не учитывает вложенный файл.

- [ ] **Step 2: Запустить тесты**

Run: `cargo test --bin disk-cleanup -- measure_matches_du_sk secrets_directory_is_skipped_and_secrets_file_is_counted symlink_to_directory_is_not_followed other_device_is_a_leaf hard_links_count_once unreadable_child_marks_parent_partial cancel_stops_between_entries`

Expected: FAIL, нет `measure`.

- [ ] **Step 3: Реализовать `list_children` и `measure`**

Рекурсия `measure` — прямая, с тем же `ScanOptions` и одним `HashSet` на верхний вызов. Вложенный вызов для поддиректории получает тот же набор, чтобы жёсткая ссылка в двух поддиректориях считалась в родителе один раз. Это и есть семантика `du` для одного запуска.

- [ ] **Step 4: Тесты проходят**

Run: та же команда, затем `cargo test --bin disk-cleanup`.

Expected: PASS, прежние тесты тоже PASS.

- [ ] **Step 5: Commit**

```bash
git add src/scan.rs src/main.rs
git commit -m "feat: measure one directory like du -sk -x"
```

---

### Task 5: Модель экрана

**Files:**
- Create: `src/model.rs`
- Modify: `src/main.rs`
- Test: `src/model.rs`

**Interfaces:**
- Consumes: `Child`, `Kind`, `Measure`
- Produces:

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Nav { Stay, Into(std::path::PathBuf), Up(std::path::PathBuf), UpSynthetic }

pub struct App { /* поля приватные */ }

impl App {
    pub fn new(roots: Vec<std::path::PathBuf>) -> Self;
    pub fn at_synthetic_root(&self) -> bool;
    pub fn current_dir(&self) -> Option<&std::path::Path>;
    pub fn entries(&self) -> &[Node];
    pub fn cursor(&self) -> usize;
    pub fn header(&self) -> Option<&Measure>;
    pub fn show_children(&mut self, children: Vec<crate::scan::Child>, listing_device: Option<u64>);
    pub fn apply_measure(&mut self, path: std::path::PathBuf, device: u64, measure: Measure);
    pub fn cached(&self, path: &std::path::Path, device: u64) -> Option<&Measure>;
    pub fn move_cursor(&mut self, delta: isize);
    pub fn enter(&mut self) -> Nav;
    pub fn back(&mut self) -> Nav;
}

pub struct Node {
    pub name: std::ffi::OsString,
    pub path: std::path::PathBuf,
    pub kind: crate::scan::Kind,
    pub excluded: bool,
    pub own_bytes: u64,
    pub measure: Option<Measure>,
}
```

`new`: один корень кладёт его в стек, `current_dir` — этот корень. Несколько корней оставляют стек пустым, `at_synthetic_root` истинно, `current_dir` — `None`.

`show_children` заменяет строки, ставит курсор на 0, запоминает `listing_device` и сортирует. Файл и ссылка сразу получают `measure: Some(Measure { total_bytes: own_bytes, partial: false })`. Обычная директория при `Some(device)` получает `measure` из кэша `(path, device)`, иначе `None`. При `None` кэш детей не подставляется. Исключённая директория всегда `measure: None`.

`apply_measure` полный результат всегда пишет в кэш `(path, device)`. Частичный в кэш не пишет. Видимую строку он меняет, только если путь есть на экране и `device` совпал с `listing_device`; на искусственном уровне (`listing_device == None`) достаточно совпадения пути. Шапку он меняет, только если путь — текущая директория и `device` совпал с `listing_device`. Курсор остаётся на пути, который был выбран до сортировки.

Сортировка как в спецификации. Сравнение имён — по `OsStr`.

`enter`: файл, ссылка, исключённая директория и отсутствие строк дают `Stay`. Иначе путь добавляется в стек и возвращается `Into`. `back`: с искусственного уровня и с единственного корня — `Stay`. Из вложенной директории — `Up(новый текущий)`. Из корня при нескольких корнях — `UpSynthetic`.

- [ ] **Step 1: Написать падающие тесты**

Проверить четыре поведения на собранных вручную `Child`, без диска:

- один корень: `current_dir` равен этому корню; `back` даёт `Stay`.
- два корня: старт синтетический; `enter` по первой строке после `show_children(корни, None)` даёт `Into`; следующий `back` даёт `UpSynthetic`.
- порядок: директория 10 байт, директория без размера, исключённая, файл 30 байт, файл 10 байт. Имена после сортировки идут в этом порядке групп. Две директории с размером 10 сортируются по имени.
- `apply_measure` полного результата заполняет `cached` для переданного `device`. Частичный `cached` не заполняет. Курсор, стоявший на файле `b`, после приезда размера директории остаётся на `b`.
- один путь и два `device` дают два разных значения `cached`. Повторный `show_children` с тем же `device` подставляет размер этого `device`, а не другого.
- `enter` на исключённой директории даёт `Stay`.
- шапка остаётся пустой, пока `apply_measure` не вызван для самой текущей директории с её `listing_device`. `apply_measure` того же пути с другим `device` шапку не меняет. Пустой список: `cursor() == 0`, `move_cursor` его не меняет.

- [ ] **Step 2: Запустить тесты**

Run: `cargo test --bin disk-cleanup -- model::`

Expected: FAIL, нет модуля `model`.

- [ ] **Step 3: Реализовать `App`**

Кэш — `HashMap<(PathBuf, u64), Measure>` внутри `App`. Сортировку вызывать и из `show_children`, и из `apply_measure`.

- [ ] **Step 4: Тесты проходят**

Run: `cargo test --bin disk-cleanup`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/model.rs src/main.rs
git commit -m "feat: keep a sortable directory cursor and size cache"
```

---

### Task 6: Фоновый подсчёт

**Files:**
- Modify: `src/scan.rs`
- Test: `src/scan.rs`

**Interfaces:**
- Consumes: `measure`, `ScanOptions`, `Measure`
- Produces:

```rust
pub enum Request {
    Measure { path: std::path::PathBuf, device: u64 },
    Stop,
}

pub enum Outcome {
    Measured { path: std::path::PathBuf, device: u64, measure: Measure },
}

pub fn spawn(
    opts: ScanOptions,
    rx: std::sync::mpsc::Receiver<Request>,
    tx: std::sync::mpsc::Sender<Outcome>,
) -> std::thread::JoinHandle<()>;
```

`device` в запросе подменяет `opts.device` на время этого `measure`. Поток читает `rx` до `Stop`, обрыва канала или `cancel == true` после очередного измерения. На `Measure` вызывает `measure` и отправляет `Outcome`, в том числе частичный. После `Stop` поток завершается.

- [ ] **Step 1: Написать падающий тест**

Создать временную директорию с файлом. Узнать её `device` через `metadata`. Запустить `spawn`. Отправить `Request::Measure` с этим путём и этим `device`. Дождаться `Outcome::Measured` с `partial == false`, тем же путём и тем же `device`. Отправить `Stop`. `join` завершается.

- [ ] **Step 2: Запустить тест**

Run: `cargo test --bin disk-cleanup -- spawn_measures_one_directory_then_stops`

Expected: FAIL, нет `spawn`.

- [ ] **Step 3: Реализовать `spawn` в `src/scan.rs`**

Цикл на `recv`. Не стартовать дополнительные потоки внутри.

- [ ] **Step 4: Тест проходит**

Run: `cargo test --bin disk-cleanup`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/scan.rs
git commit -m "feat: measure directories on one worker thread"
```

---

### Task 7: TUI и запуск

**Files:**
- Modify: `Cargo.toml`
- Create: `src/ui.rs`
- Modify: `src/main.rs`
- Create: `README.md`
- Test: `src/ui.rs`

**Interfaces:**
- Consumes: `Args`, `App`, `Nav`, `Request`, `Outcome`, `spawn`, `list_children`, `ScanOptions`, `format_bytes`, `allocated_bytes` не нужен напрямую
- Produces:

```rust
pub struct Row {
    pub name: String,
    pub size: String,
    pub marker: &'static str,
    pub bar: String,
    pub selected: bool,
}

pub enum Action { Up, Down, Enter, Back, Quit }

pub fn view_rows(app: &crate::model::App) -> Vec<Row>;
pub fn header_text(app: &crate::model::App) -> String;
pub fn action_from_key(key: crossterm::event::KeyEvent) -> Option<Action>;
pub fn draw(frame: &mut ratatui::Frame, app: &crate::model::App);

pub const FOOTER: &str = "j/k move   enter open   backspace up   q quit";
```

`size` строки: полный `Measure` и частичный рисуются через `format_bytes`. Нет `Measure` у обычной директории — `…`. Исключённая — `—`. `marker`: исключённая `excluded`, частичная `partial`, иначе пустая строка. `bar`: 16 символов, доля `total_bytes` от максимума известных размеров на экране, символ `█` и хвост `░`. Неизвестные и исключённые — пустая `bar`. Шапка для директории: `path` и размер или `…`. Для искусственного корня шапка ровно `roots`, без числа.

Клавиши только `KeyEventKind::Press` и `Repeat`. Down и `j` дают `Action::Down`. Up и `k` дают `Action::Up`. Enter, Right и `l` дают `Action::Enter`. Backspace, Left и `h` дают `Action::Back`. `q` и Esc дают `Action::Quit`. Остальное даёт `None`. `draw` печатает `FOOTER` как есть.

`draw` показывает шапку, строки `view_rows` и подвал `j/k move   enter open   backspace up   q quit`. Выбранная строка выделена `Reversed`.

`main` делает следующее. Парсит `Args`. Если корня на диске нет, печатает ошибку и выходит с кодом 1. Создаёт `App`. Для открытой директории сразу вызывает `list_children` и запоминает её `device` через `symlink_metadata`. Для искусственного уровня строит `Child` на каждый корень без рекурсии и без общего `device`. Ставит `show_children`. Запускает `spawn`. В очередь кладёт `Request::Measure`: для шапки и для каждого неисключённого ребёнка-директории без кэша передаёт `device` открытой директории, а не устройство ребёнка. Поэтому точка монтирования в списке родителя остаётся листом. После `Enter` новая граница — `device` уже открытой директории, и тот же путь измеряется заново с этой границей. На искусственном уровне у каждой строки-корня свой `device`. В цикле: `event::poll` на 100 мс, слить готовые `Outcome` в `apply_measure`, на навигацию снова синхронно вызвать `list_children` и дополнить очередь. `Quit` ставит `cancel`, посылает `Stop`, делает `join` и восстанавливает терминал. Ошибка `list_children` не роняет процесс: строки пустые, шапка получает `Measure { total_bytes: 0, partial: true }`.

- [ ] **Step 1: Добавить зависимости и падающие тесты вида**

`ratatui = "0.29"`, `crossterm = "0.28"`.

Тесты без терминала:

- директория без `Measure` даёт `size == "…"` и пустую полоску.
- исключённая даёт `size == "—"`, `marker == "excluded"`.
- частичные 1536 байта дают `size == "1.5KB"`, `marker == "partial"`.
- две директории на 1024 и 512 байт: у первой `bar` из 16 `█`, у второй 8 `█` и 8 `░`.
- `header_text` искусственного корня равен `roots`.
- `action_from_key` для `j`, `k`, Enter, Backspace, `q`, Esc даёт `Down`, `Up`, `Enter`, `Back`, `Quit`, `Quit`.
- символ `x` даёт `None`.
- `FOOTER` равен `j/k move   enter open   backspace up   q quit`.

- [ ] **Step 2: Запустить тесты**

Run: `cargo test --bin disk-cleanup -- ui::`

Expected: FAIL, нет `view_rows`.

- [ ] **Step 3: Реализовать `src/ui.rs` и цикл в `src/main.rs`**

Текстовые функции покрыты тестами. Цикл терминала писать прямо в `main`: включить raw mode, войти в alternate screen, создать `Terminal<CrosstermBackend<_>>`, рисовать `draw`, выйти в `defer`-стиле через явный восстановитель, который выполняется и при `Quit`, и при ошибке рисования.

- [ ] **Step 4: Тесты и ручной прогон**

Run: `cargo test --bin disk-cleanup`

Expected: PASS.

Затем собрать фикстуру и открыть её:

```bash
fixture=$(mktemp -d)
mkdir -p "$fixture/secrets" "$fixture/keep"
dd if=/dev/zero of="$fixture/keep/big" bs=1024 count=256 status=none
dd if=/dev/zero of="$fixture/secrets/hidden" bs=1024 count=256 status=none
cargo run -- --root "$fixture"
```

Ожидание на экране: есть `keep`, есть строка `secrets` с `—` и `excluded`, нет размера, в который вошёл бы `hidden`. `q` возвращает обычный терминал. После этого удалить фикстуру.

- [ ] **Step 5: Написать `README.md`**

Коротко, на русском: бинарник показывает размеры; удаления нет; `cleanup.sh` — прежняя утилита. Привести команды `cargo run --` и `cargo run -- --root ~/dev --exclude build`. Описать умолчания `HOME` и `secrets`, разницу имени и пути, клавиши из подвала.

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml Cargo.lock src/ui.rs src/main.rs README.md
git commit -m "feat: browse directory sizes in a tui"
```
