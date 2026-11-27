use eframe::egui;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const MAX_INDEX: u64 = 56_000_000;
const MAX_TRANSFER: u64 = 128 * 1024 * 1024;
const SDK_URL: &str = "https://dl.google.com/android/repository/platform-tools-latest-windows.zip";

fn err(s: impl Into<String>) -> io::Error { io::Error::other(s.into()) }

fn command(adb: &Path) -> Command {
    let mut c = Command::new(adb);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    c.stdin(Stdio::null());
    c
}

fn checked(output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        return Err(err(format!("ADB: {}", String::from_utf8_lossy(&output.stderr).trim())).into());
    }
    Ok(output.stdout)
}

fn run(adb: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked(command(adb).args(args).output()?)
}

fn remote(adb: &Path, serial: &str, script: &str) -> Result<Vec<u8>> {
    run(adb, &["-s", serial, "shell", "-T", script])
}

fn app_dir() -> Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA").ok_or_else(|| err("LOCALAPPDATA not set"))?;
    Ok(PathBuf::from(root).join("HPMA-Translator"))
}

fn installed_adb() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(dir) = app_dir() { candidates.push(dir.join("platform-tools").join("adb.exe")); }
    for env in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(root) = std::env::var_os(env) {
            candidates.push(PathBuf::from(root).join("platform-tools").join("adb.exe"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|p| p.join("adb.exe")));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn install_adb() -> Result<PathBuf> {
    if let Some(path) = installed_adb() { return Ok(path); }
    let root = app_dir()?;
    fs::create_dir_all(&root)?;
    let stage = tempfile::tempdir_in(&root)?;
    let archive = stage.path().join("platform-tools.zip");
    let response = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60)).build().get(SDK_URL).call()?;
    let mut output = File::create(&archive)?;
    let n = io::copy(&mut response.into_reader().take(MAX_TRANSFER + 1), &mut output)?;
    if n > MAX_TRANSFER { return Err(err("Platform-tools download exceeds limit").into()); }
    drop(output);
    let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
    let mut total = 0u64;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let Some(name) = entry.enclosed_name() else { return Err(err("Unsafe SDK archive path").into()); };
        if !name.starts_with("platform-tools") { continue; }
        let out = stage.path().join(&name);
        if entry.is_dir() { fs::create_dir_all(&out)?; continue; }
        total = total.checked_add(entry.size()).ok_or_else(|| err("SDK size overflow"))?;
        if total > 256 * 1024 * 1024 { return Err(err("SDK extraction exceeds limit").into()); }
        fs::create_dir_all(out.parent().ok_or_else(|| err("Invalid SDK path"))?)?;
        let size = entry.size();
        let actual = io::copy(&mut (&mut entry).take(size + 1), &mut File::create(out)?)?;
        if actual != size { return Err(err("SDK entry size mismatch").into()); }
    }
    let target = root.join("platform-tools");
    let staged = stage.path().join("platform-tools");
    if !staged.join("adb.exe").is_file() { return Err(err("ADB missing from SDK archive").into()); }
    if target.exists() { return Err(err("Platform-tools directory already exists; select adb.exe manually").into()); }
    fs::rename(staged, &target)?;
    let adb = target.join("adb.exe");
    run(&adb, &["version"])?;
    Ok(adb)
}

#[derive(Clone)]
struct Device { serial: String, state: String, detail: String }

fn parse_devices(s: &str) -> Vec<Device> {
    s.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        let serial = words.next()?;
        let state = words.next()?;
        if !matches!(state, "device" | "unauthorized" | "offline" | "recovery" | "sideload" | "no") { return None; }
        Some(Device { serial: serial.into(), state: state.into(), detail: words.collect::<Vec<_>>().join(" ") })
    }).collect()
}

fn devices(adb: &Path) -> Result<Vec<Device>> {
    let bytes = run(adb, &["devices", "-l"])?;
    Ok(parse_devices(&String::from_utf8_lossy(&bytes)))
}

fn valid_package(s: &str) -> bool {
    s.contains('.') && s.split('.').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
}

fn packages(adb: &Path, serial: &str) -> Result<Vec<String>> {
    let bytes = run(adb, &["-s", serial, "shell", "pm", "list", "packages", "-3"])?;
    let mut names: Vec<_> = String::from_utf8_lossy(&bytes).lines().filter_map(|l| l.trim().strip_prefix("package:"))
        .filter(|s| valid_package(s)).map(str::to_owned).collect();
    names.sort(); names.dedup(); Ok(names)
}

fn game_name(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    s.contains("harrypotter") || s.contains("harry_potter") || s.contains("hpma") || s.contains("magicawakened")
}

fn quote(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }

fn roots(package: &str) -> Vec<String> {
    ["data", "obb", "media"].iter().map(|kind| format!("/sdcard/Android/{kind}/{package}")).collect()
}

fn within(path: &str, root: &str) -> bool {
    path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/') && !rest.split('/').any(|part| part == ".." || part == "."))
}

#[derive(Clone, Serialize)]
struct Hit { id: u32, name: String, offset: u64, packed: u64, plain: u32, flags: u32 }

#[derive(Clone, Serialize)]
struct Entry {
    path: String,
    size: u64,
    kind: String,
    index_status: String,
    hits: Vec<Hit>,
    #[serde(skip)]
    selected: bool,
}

fn kind(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name.ends_with(".npk") || name.ends_with(".nxpk") { "NPK" }
    else if name.ends_with(".dbxz") || name.ends_with(".dbxhz") { "DBX" }
    else if name.starts_with("resdb") || name.starts_with("filelist") || name.contains("manifest") || name.contains("patchlist") || name.contains("version") || name.contains("locale") || name.contains("language") || name.contains("localiz") || name.ends_with(".idx") { "INDEX / META" }
    else { "OTHER" }
}

#[derive(Clone, Default, Serialize)]
struct Scan { package: String, roots: Vec<String>, notes: Vec<String>, files: Vec<Entry> }

fn parse_stat(line: &str, root: &str) -> Option<Entry> {
    let (size, path) = line.split_once(' ')?;
    let size = size.parse().ok()?;
    if !within(path, root) { return None; }
    let kind = kind(path).to_owned();
    Some(Entry { path: path.into(), size, kind, index_status: String::new(), hits: Vec::new(), selected: false })
}

fn known_ids() -> BTreeMap<u32, String> {
    let mut ids = BTreeMap::new();
    for (group, shards) in [("language_name_text_os_en", 6), ("language_text_os_en", 8), ("language_text_old_os_en", 7), ("old_language_name_text_os_en", 4), ("old_language_text_os_en", 5)] {
        let stem = format!("dbx_new\\{group}");
        for name in std::iter::once(format!("{stem}.dbxhz")).chain((0..shards).map(|i| {
            if i == 0 { format!("{stem}.dbxz") } else { format!("{stem}_{i}.dbxz") }
        })) {
            ids.insert(crate::nxpk::murmur(name.as_bytes(), 0x9747b28c), name);
        }
    }
    ids
}

fn word(b: &[u8], pos: usize) -> u32 { u32::from_le_bytes(b[pos..pos + 4].try_into().unwrap()) }

fn range(adb: &Path, serial: &str, path: &str, offset: u64, length: u64, size: u64) -> Result<Vec<u8>> {
    if length > MAX_TRANSFER || offset.checked_add(length).is_none_or(|end| end > size) {
        return Err(err("Invalid remote byte range").into());
    }
    if length == 0 { return Ok(Vec::new()); }
    let block = 4096u64;
    let skip = offset / block;
    let prefix = offset % block;
    let blocks = (prefix + length).div_ceil(block);
    let script = format!("dd if={} bs=4096 skip={skip} count={blocks} ", quote(path));
    let bytes = remote(adb, serial, &script)?;
    let end = (prefix + length) as usize;
    if bytes.len() < end || bytes.len() as u64 > blocks * block {
        return Err(err(format!("Remote read returned {} bytes, expected at least {end}, at offset {offset}", bytes.len())).into());
    }
    Ok(bytes[prefix as usize..end].to_vec())
}

fn inspect(adb: &Path, serial: &str, entry: &Entry, ids: &BTreeMap<u32, String>) -> Result<(usize, Vec<Hit>)> {
    if entry.size < 24 { return Err(err("Short archive").into()); }
    let header = range(adb, serial, &entry.path, 0, 24, entry.size)?;
    if &header[..4] != b"NXPK" { return Err(err("Not a supported NXPK header").into()); }
    let count = u64::from(word(&header, 4));
    let offset = u64::from(word(&header, 20));
    let length = count * 28;
    if offset < 24 || length > MAX_INDEX || offset + length != entry.size {
        return Err(err("Unsupported NXPK index layout").into());
    }
    let data = range(adb, serial, &entry.path, offset, length, entry.size)?;
    let mut hits = Vec::new();
    for row in data.chunks_exact(28) {
        let id = word(row, 0);
        let start = u64::from(word(row, 4));
        let packed = u64::from(word(row, 8));
        if start < 24 || start + packed > offset { return Err(err("NXPK entry outside payload").into()); }
        if let Some(name) = ids.get(&id) {
            hits.push(Hit { id, name: name.clone(), offset: start, packed, plain: word(row, 12), flags: word(row, 24) });
        }
    }
    Ok((count as usize, hits))
}

fn scan(adb: &Path, serial: &str, package: &str, notify: &impl Fn(String)) -> Result<Scan> {
    if !valid_package(package) { return Err(err("Invalid package name").into()); }
    let installed = run(adb, &["-s", serial, "shell", "pm", "path", package])?;
    if !String::from_utf8_lossy(&installed).lines().any(|l| l.starts_with("package:")) {
        return Err(err("Package is not installed").into());
    }
    let mut report = Scan { package: package.into(), roots: roots(package), ..Default::default() };
    for root in &report.roots {
        notify(format!("Сканирование: {root}"));
        let script = format!("if [ -d {q} ]; then find {q} -type f -exec stat -c '%s %n' {{}} +; else echo 'DIRECTORY_UNAVAILABLE'; fi", q = quote(root));
        let output = command(adb).args(["-s", serial, "shell", &script]).output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() { report.notes.push(format!("{root}: {}", stderr.trim())); }
        if !output.status.success() { report.notes.push(format!("{root}: command failed ({})", output.status)); }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(entry) = parse_stat(line.trim_end_matches('\r'), root) { report.files.push(entry); }
            else if !line.trim().is_empty() { report.notes.push(format!("{root}: {line}")); }
        }
    }
    report.files.sort_by(|a, b| a.path.cmp(&b.path));
    report.files.dedup_by(|a,b| a.path == b.path);
    for entry in &mut report.files {
        let lower = entry.path.to_ascii_lowercase();
        entry.selected = entry.size <= MAX_TRANSFER &&
            (entry.kind == "INDEX / META" && entry.size <= 8 * 1024 * 1024 ||
             entry.kind == "DBX" && (lower.contains("_en.") || lower.contains("_en_")));
    }
    report.notes.push("Only accessible external package directories were scanned. Private /data/data was not accessed.".into());
    Ok(report)
}

fn pull_file(adb: &Path, serial: &str, entry: &Entry, output: &Path) -> Result<()> {
    if entry.size > MAX_TRANSFER {
        return Err(err("Full file exceeds 128 MiB").into());
    }
    checked(command(adb).args(["-s", serial, "pull", &entry.path]).arg(output).output()?)?;
    if output.metadata()?.len() != entry.size {
        return Err(err("Pulled file size differs from scan; rescan resources").into());
    }
    Ok(())
}

fn inspect_local(file: &mut File, size: u64, ids: &BTreeMap<u32, String>) -> Result<(Vec<u8>, Vec<Hit>)> {
    let mut header = [0; 24];
    file.read_exact(&mut header)?;
    if &header[..4] != b"NXPK" {
        return Err(err("Not a supported NXPK header").into());
    }
    let count = u64::from(word(&header, 4));
    let offset = u64::from(word(&header, 20));
    let length = count * 28;
    if offset < 24 || length > MAX_INDEX || offset + length != size {
        return Err(err("Unsupported NXPK index layout").into());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; length as usize];
    file.read_exact(&mut data)?;
    let mut hits = Vec::new();
    for row in data.chunks_exact(28) {
        let id = word(row, 0);
        let start = u64::from(word(row, 4));
        let packed = u64::from(word(row, 8));
        if start < 24 || start + packed > offset {
            return Err(err("NXPK entry outside payload").into());
        }
        if let Some(name) = ids.get(&id) {
            hits.push(Hit { id, name: name.clone(), offset: start, packed, plain: word(row, 12), flags: word(row, 24) });
        }
    }
    let mut index = header.to_vec();
    index.extend(data);
    Ok((index, hits))
}

fn export_downloaded_tables(adb: &Path, serial: &str, scan: &Scan, parent: &Path, notify: &impl Fn(String)) -> Result<PathBuf> {
    let stage = tempfile::Builder::new().prefix("hpma_downloaded_texts_").tempdir_in(parent)?;
    let mut manifest = Vec::new();
    let ids = known_ids();
    let candidates: Vec<_> = scan.files.iter().filter(|e| e.path.ends_with("/Documents/res.npk") || e.path.ends_with("/Documents/res/resdb")).collect();
    if candidates.is_empty() {
        return Err(err("Downloaded Documents/res.npk and resdb not found").into());
    }
    for (i, entry) in candidates.iter().enumerate() {
        if !scan.roots.iter().any(|r| within(&entry.path, r)) {
            return Err(err("Path outside selected game").into());
        }
        notify(format!("Загрузка {}/{}: {:.1} МиБ — {}", i + 1, candidates.len(), entry.size as f64 / 1048576., entry.path));
        let scratch = tempfile::tempdir_in(parent)?;
        let local = scratch.path().join("resource.bin");
        pull_file(adb, serial, entry, &local)?;
        if entry.path.ends_with("/resdb") {
            let name = format!("resdb_{i}.bin");
            fs::copy(&local, stage.path().join(&name))?;
            manifest.push(serde_json::json!({"remote": entry.path, "local": name, "size": entry.size}));
            continue;
        }
        notify(format!("Чтение локального индекса: {}", entry.path));
        let mut file = File::open(&local)?;
        match inspect_local(&mut file, entry.size, &ids) {
            Ok((index, hits)) => {
                let index_name = format!("index_{i}.bin");
                fs::write(stage.path().join(&index_name), index)?;
                manifest.push(serde_json::json!({"remote": entry.path, "index": index_name, "hits": hits.len()}));
                for (j, hit) in hits.iter().enumerate() {
                    if hit.packed > MAX_TRANSFER {
                        return Err(err("Candidate exceeds size limit").into());
                    }
                    notify(format!("Извлечение текста {}/{}: {}", j + 1, hits.len(), hit.name));
                    file.seek(SeekFrom::Start(hit.offset))?;
                    let mut bytes = vec![0; hit.packed as usize];
                    file.read_exact(&mut bytes)?;
                    let name = format!("{i}_{j}_{:08X}.bin", hit.id);
                    fs::write(stage.path().join(&name), bytes)?;
                    manifest.push(serde_json::json!({"remote": entry.path, "local": name, "nxpk": hit}));
                }
            }
            Err(error) => {
                file.seek(SeekFrom::Start(0))?;
                let mut header = Vec::new();
                (&mut file).take(256).read_to_end(&mut header)?;
                let name = format!("header_{i}.bin");
                fs::write(stage.path().join(&name), header)?;
                manifest.push(serde_json::json!({"remote": entry.path, "header": name, "error": error.to_string()}));
            }
        }
    }
    fs::write(stage.path().join("extraction_manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    fs::write(stage.path().join("android_report.json"), serde_json::to_vec_pretty(scan)?)?;
    Ok(stage.keep())
}

fn inspect_all(adb: &Path, serial: &str, mut scan: Scan, notify: &impl Fn(String)) -> Result<Scan> {
    let ids = known_ids();
    let total = scan.files.iter().filter(|e| e.kind == "NPK").count();
    let mut done = 0;
    for entry in scan.files.iter_mut().filter(|e| e.kind == "NPK") {
        done += 1;
        notify(format!("Индекс NPK {done}/{total}: {}", entry.path));
        match inspect(adb, serial, entry, &ids) {
            Ok((count, hits)) => {
                entry.index_status = format!("{count} entries; {} English matches", hits.len());
                if !hits.is_empty() { entry.selected = true; }
                entry.hits = hits;
            }
            Err(e) => entry.index_status = e.to_string(),
        }
    }
    Ok(scan)
}

fn export(adb: &Path, serial: &str, scan: &Scan, parent: &Path, notify: &impl Fn(String)) -> Result<PathBuf> {
    let stage = tempfile::Builder::new().prefix("hpma_phone_").tempdir_in(parent)?;
    let mut manifest = Vec::new();
    let total = scan.files.iter().filter(|e| e.selected).count();
    let mut done = 0;
    for (i, entry) in scan.files.iter().enumerate().filter(|(_, e)| e.selected) {
        done += 1;
        notify(format!("Извлечение {done}/{total}: {}", entry.path));
        if !scan.roots.iter().any(|r| within(&entry.path, r)) { return Err(err("Path outside selected game").into()); }
        if !entry.hits.is_empty() {
            for (j, hit) in entry.hits.iter().enumerate() {
                notify(format!("Извлечение {done}/{total}, ресурс {}/{}: {}", j+1, entry.hits.len(), hit.name));
                let result = range(adb, serial, &entry.path, hit.offset, hit.packed, entry.size);
                match result {
                    Ok(data) => {
                        let name = format!("{i:06}_{j:03}_{:08X}.bin", hit.id);
                        fs::write(stage.path().join(&name), data)?;
                        manifest.push(serde_json::json!({"local": name, "remote": entry.path, "nxpk": hit}));
                    }
                    Err(e) => manifest.push(serde_json::json!({"remote": entry.path, "nxpk": hit, "error": e.to_string()})),
                }
            }
        } else if entry.size <= MAX_TRANSFER {
            let suffix = entry.path.rsplit('.').next().filter(|s| s.len() <= 10 && s.bytes().all(|c| c.is_ascii_alphanumeric())).unwrap_or("bin");
            let name = format!("{i:06}.{suffix}");
            let output = stage.path().join(&name);
            let result = command(adb).args(["-s", serial, "pull", &entry.path]).arg(&output).output();
            match result {
                Ok(result) if result.status.success() && output.metadata().is_ok_and(|m| m.len() == entry.size) => {
                    manifest.push(serde_json::json!({"local": name, "remote": entry.path, "size": entry.size}));
                }
                result => {
                    let _ = fs::remove_file(output);
                    let message = match result { Ok(r) => format!("{}; {}", r.status, String::from_utf8_lossy(&r.stderr)), Err(e) => e.to_string() };
                    manifest.push(serde_json::json!({"remote": entry.path, "error": message}));
                }
            }
        } else {
            manifest.push(serde_json::json!({"remote": entry.path, "error": "Full file exceeds 128 MiB; inspect NXPK index instead"}));
        }
    }
    fs::write(stage.path().join("android_report.json"), serde_json::to_vec_pretty(&scan)?)?;
    fs::write(stage.path().join("extraction_manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(stage.keep())
}

enum Event { Status(String), Adb(PathBuf), Devices(Vec<Device>), Packages(Vec<String>), Scan(Scan), Export(PathBuf), Error(String) }

#[derive(Default)]
pub struct Panel {
    adb: Option<PathBuf>,
    devices: Vec<Device>,
    serial: String,
    packages: Vec<String>,
    package: String,
    all_packages: bool,
    show_all_files: bool,
    scan: Option<Scan>,
    status: String,
    rx: Option<Receiver<Event>>,
    filter: String,
}

impl Panel {
    pub fn is_busy(&self) -> bool { self.rx.is_some() }

    fn launch(&mut self, ctx: &egui::Context, label: &str, job: impl FnOnce(&dyn Fn(String)) -> Result<Event> + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.status = label.into();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let notify = |s| { let _ = tx.send(Event::Status(s)); ctx.request_repaint(); };
            let result = job(&notify).unwrap_or_else(|e| Event::Error(e.to_string()));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        while let Some(rx) = &self.rx {
            let event = match rx.try_recv() {
                Ok(e) => e,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => Event::Error("Рабочий поток завершился".into()),
            };
            match event {
                Event::Status(s) => { self.status = s; continue; }
                Event::Adb(path) => { self.adb = Some(path); self.status = "ADB готов. Обнови список устройств.".into(); }
                Event::Devices(devices) => {
                    self.devices = devices;
                    self.serial = self.devices.iter().find(|d| d.state == "device").map(|d| d.serial.clone()).unwrap_or_default();
                    self.packages.clear(); self.package.clear(); self.scan = None;
                    self.status = format!("Устройств: {}. Если unauthorized — подтверди отладку на телефоне.", self.devices.len());
                }
                Event::Packages(packages) => {
                    self.packages = packages;
                    self.package = self.packages.iter().find(|p| game_name(p)).cloned().unwrap_or_default();
                    self.scan = None;
                    self.status = format!("Найдено приложений: {}. Выбери игру.", self.packages.len());
                }
                Event::Scan(scan) => { self.status = format!("Файлов: {}; примечаний: {}", scan.files.len(), scan.notes.len()); self.scan = Some(scan); }
                Event::Export(path) => { self.status = format!("Отчёт и выбранные ресурсы сохранены: {}", path.display()); }
                Event::Error(e) => self.status = format!("Ошибка: {e}"),
            }
            self.rx = None;
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, apk_busy: bool) {
        self.poll();
        if self.adb.is_none() { self.adb = installed_adb(); }
        let busy = self.is_busy();
        if busy { ctx.request_repaint_after(Duration::from_millis(100)); }
        ui.label("Подключи телефон по USB, включи отладку и подтверди доступ на телефоне.");
        ui.small("Только чтение доступных каталогов выбранной игры; без root и изменений на телефоне.");
        ui.add_enabled_ui(!busy && !apk_busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Выбрать adb.exe").clicked() {
                    if let Some(path) = rfd::FileDialog::new().add_filter("ADB", &["exe"]).pick_file() {
                        self.adb = Some(path); self.devices.clear(); self.serial.clear(); self.packages.clear(); self.package.clear(); self.scan = None;
                    }
                }
                if ui.add_enabled(self.adb.is_none(), egui::Button::new("Скачать ADB (Google)")).on_hover_text("Загрузка официальных Android Platform-Tools; установка вручную не нужна").clicked() {
                    self.launch(ctx, "Загрузка Android Platform-Tools...", |_| Ok(Event::Adb(install_adb()?)));
                }
                if let Some(adb) = self.adb.clone() {
                    if ui.button("Обновить устройства").clicked() {
                        self.launch(ctx, "Поиск устройств...", move |_| Ok(Event::Devices(devices(&adb)?)));
                    }
                }
            });
            if let Some(adb) = &self.adb { ui.small(format!("ADB обнаружен: {}", adb.display())); }
            let before = self.serial.clone();
            egui::ComboBox::from_id_salt("phone-device").selected_text(if self.serial.is_empty() { "Выбери устройство" } else { &self.serial }).show_ui(ui, |ui| {
                for d in &self.devices {
                    ui.add_enabled_ui(d.state == "device", |ui| {
                        ui.selectable_value(&mut self.serial, d.serial.clone(), format!("{} · {} {}", d.serial, d.state, d.detail));
                    });
                }
            });
            if before != self.serial { self.packages.clear(); self.package.clear(); self.scan = None; }
            if let Some(adb) = self.adb.clone() {
                if ui.add_enabled(!self.serial.is_empty(), egui::Button::new("Найти приложения")).clicked() {
                    let serial = self.serial.clone();
                    self.launch(ctx, "Чтение списка приложений...", move |_| Ok(Event::Packages(packages(&adb, &serial)?)));
                }
            }
            ui.checkbox(&mut self.all_packages, "Показать все установленные пользовательские приложения");
            let before = self.package.clone();
            egui::ComboBox::from_id_salt("phone-package").selected_text(if self.package.is_empty() { "Выбери HPMA" } else { &self.package }).show_ui(ui, |ui| {
                for package in self.packages.iter().filter(|p| self.all_packages || game_name(p)) {
                    ui.selectable_value(&mut self.package, package.clone(), package);
                }
            });
            if before != self.package { self.scan = None; }
            if let Some(adb) = self.adb.clone() {
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!self.serial.is_empty() && !self.package.is_empty(), egui::Button::new("Сканировать ресурсы")).clicked() {
                        let serial = self.serial.clone(); let package = self.package.clone();
                        let adb = adb.clone();
                        self.launch(ctx, "Сканирование...", move |notify| Ok(Event::Scan(scan(&adb, &serial, &package, &|s| notify(s))?)));
                    }
                    if ui.add_enabled(self.scan.is_some(), egui::Button::new("Извлечь загруженную локализацию")).on_hover_text("Копирует только Documents/res.npk и resdb во временную папку, извлекает совпадения и удаляет временные копии").clicked() {
                        if let (Some(scan), Some(parent)) = (self.scan.clone(), rfd::FileDialog::new().pick_folder()) {
                            let serial = self.serial.clone(); let adb = adb.clone();
                            self.launch(ctx, "Извлечение загруженной локализации...", move |notify| Ok(Event::Export(export_downloaded_tables(&adb, &serial, &scan, &parent, &|s| notify(s))?)));
                        }
                    }
                    if ui.add_enabled(self.scan.is_some(), egui::Button::new("Проверить индексы NPK")).clicked() {
                        if let Some(scan) = self.scan.clone() {
                            let serial = self.serial.clone(); let adb = adb.clone();
                            self.launch(ctx, "Чтение индексов...", move |notify| Ok(Event::Scan(inspect_all(&adb, &serial, scan, &|s| notify(s))?)));
                        }
                    }
                    if ui.add_enabled(self.scan.is_some(), egui::Button::new("Сохранить отчёт и выбранное")).clicked() {
                        if let (Some(scan), Some(parent)) = (self.scan.clone(), rfd::FileDialog::new().pick_folder()) {
                            let serial = self.serial.clone(); let adb = adb.clone();
                            self.launch(ctx, "Сохранение...", move |notify| Ok(Event::Export(export(&adb, &serial, &scan, &parent, &|s| notify(s))?)));
                        }
                    }
                });
            }
        });
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| { if busy { ui.spinner(); } ui.label(&self.status); });
            if apk_busy { ui.small("Дождись завершения операции APK."); }
        });
        if let Some(scan) = &mut self.scan {
            ui.label(format!("Всего файлов: {} · NPK: {} · DBX: {} · совпадений EN: {}", scan.files.len(),
                scan.files.iter().filter(|e| e.kind == "NPK").count(), scan.files.iter().filter(|e| e.kind == "DBX").count(),
                scan.files.iter().map(|e| e.hits.len()).sum::<usize>()));
            for note in scan.notes.iter().take(4) { ui.small(note); }
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.show_all_files, "Все файлы");
                ui.label("Фильтр:");
                ui.text_edit_singleline(&mut self.filter);
            });
            let filter = self.filter.to_ascii_lowercase();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for entry in scan.files.iter_mut().filter(|e| (self.show_all_files || e.kind != "OTHER") && e.path.to_ascii_lowercase().contains(&filter)) {
                    ui.horizontal_wrapped(|ui| {
                        let allowed = !entry.hits.is_empty() || (entry.size <= MAX_TRANSFER && entry.kind != "OTHER");
                        ui.add_enabled(!busy && allowed, egui::Checkbox::without_text(&mut entry.selected));
                        ui.label(format!("{} · {:.2} МиБ · {}", entry.kind, entry.size as f64 / 1048576., entry.path));
                        if !entry.index_status.is_empty() { ui.small(&entry.index_status); }
                    });
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_device_states() {
        let d = parse_devices("List of devices attached\nabc device model:Phone\nxyz unauthorized\n");
        assert_eq!(d.len(), 2);
        assert_eq!(d[1].state, "unauthorized");
    }

    #[test]
    fn restricts_game_paths() {
        let root = "/sdcard/Android/data/com.game";
        assert!(parse_stat("512 /sdcard/Android/data/com.game/files/res.npk", root).is_some());
        assert!(parse_stat("512 /sdcard/Android/data/com.game2/files/res.npk", root).is_none());
        assert!(!within("/sdcard/Android/data/com.game/../other/x", root));
        assert!(!valid_package("com.game;whoami"));
        assert_eq!(quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn local_index_extracts_known_table() {
        let ids = known_ids();
        let id = *ids.keys().next().unwrap();
        let mut data = b"NXPK".to_vec();
        for value in [1u32, 0, 0, 0, 28] {
            data.extend(value.to_le_bytes());
        }
        data.extend(b"test");
        for value in [id, 24, 4, 4, 0, 0, 0x10000] {
            data.extend(value.to_le_bytes());
        }
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &data).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let (index, hits) = inspect_local(&mut file, data.len() as u64, &ids).unwrap();
        assert_eq!(index.len(), 52);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].offset, 24);
    }

    #[test]
    fn expected_english_ids() {
        assert_eq!(known_ids().len(), 38);
    }
}
