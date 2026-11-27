#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod apk;
mod nxpk;
mod progress;
mod localization;
mod signing;
mod phone;

use eframe::egui;
use std::{path::PathBuf, sync::{mpsc::{self, Receiver}, Arc, Mutex}, thread};

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 640.0])
            .with_min_inner_size([600.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native("HPMA Translator", options, Box::new(|_| Ok(Box::new(App::default()))))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation { Scan, Extract, Locate, Export, Patch, Sign }

#[derive(Default)]
struct App {
    apk: Option<PathBuf>,
    report: String,
    status: String,
    task: Option<Receiver<Result<String, String>>>,
    extracting: bool,
    phone_tab: bool,
    phone: phone::Panel,
    progress: Arc<Mutex<progress::State>>,
}

impl App {
    fn start(&mut self, ctx: &egui::Context, path: PathBuf, output: Option<PathBuf>, operation: Operation, translations: Option<PathBuf>) {
        self.extracting = output.is_some();
        self.status = match operation {
            Operation::Scan => "Анализ APK...",
            Operation::Extract => "Извлечение ресурсов...",
            Operation::Locate => "Поиск таблиц локализации...",
            Operation::Export => "Экспорт английских текстов...",
            Operation::Patch => "Пересборка и подписание APK...",
            Operation::Sign => "Выравнивание и подписание APK...",
        }.into();
        if !self.extracting {
            self.report.clear();
        }
        let (tx, rx) = mpsc::channel();
        self.task = Some(rx);
        let ctx = ctx.clone();
        let state = Arc::clone(&self.progress);
        if let Ok(mut current) = state.lock() {
            *current = progress::State::default();
        }
        thread::spawn(move || {
            let mut report_progress = |operation: &str, done: u64, total: u64| {
                if let Ok(mut current) = state.lock() {
                    *current = progress::State { operation: operation.to_owned(), done, total };
                }
                ctx.request_repaint();
            };
            let result = match output {
                Some(folder) if operation == Operation::Sign => apk::sign_existing(&path, &folder, &mut report_progress),
                Some(folder) if operation == Operation::Patch => match translations {
                    Some(translations) => apk::patch(&path, &translations, &folder, &mut report_progress),
                    None => Err(std::io::Error::other("Translation folder not selected").into()),
                },
                Some(folder) if operation == Operation::Export => apk::export_texts(&path, &folder, &mut report_progress),
                Some(folder) if operation == Operation::Locate => apk::locate(&path, &folder, &mut report_progress),
                Some(folder) => apk::extract(&path, &folder, &mut report_progress),
                None => apk::scan(&path, &mut report_progress),
            };
            let _ = tx.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if let Some(rx) = &self.task {
            let result = match rx.try_recv() {
                Ok(value) => Some(value),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("Рабочий поток завершился неожиданно".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.task = None;
                match result {
                    Ok(value) if self.extracting => self.status = value,
                    Ok(value) => {
                        self.report = value;
                        self.status = "Анализ завершён".into();
                    }
                    Err(error) => self.status = format!("Ошибка: {error}"),
                }
            }
        }
        let busy = self.task.is_some();
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("HPMA Translator");
            ui.label(concat!("Исследование игровых ресурсов · ", env!("CARGO_PKG_VERSION")));
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.phone_tab, false, "APK");
                ui.selectable_value(&mut self.phone_tab, true, "Android / ADB");
            });
            ui.separator();
            if self.phone_tab {
                self.phone.ui(ctx, ui, busy);
                return;
            }
            if self.phone.is_busy() {
                ui.label("Операция Android выполняется в другой вкладке.");
                return;
            }
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("Выбрать APK")).clicked() {
                    if let Some(path) = rfd::FileDialog::new().add_filter("Android APK", &["apk"]).pick_file() {
                        self.apk = Some(path.clone());
                        self.start(ctx, path, None, Operation::Scan, None);
                    }
                }
                if ui.add_enabled(!busy && self.apk.is_some(), egui::Button::new("Повторить анализ")).clicked() {
                    if let Some(path) = self.apk.clone() {
                        self.start(ctx, path, None, Operation::Scan, None);
                    }
                }
                if ui.add_enabled(!busy && !self.report.is_empty(), egui::Button::new("Сохранить отчёт")).clicked() {
                    if let Some(path) = rfd::FileDialog::new().set_file_name("apk_report.txt").add_filter("Text", &["txt"]).save_file() {
                        self.status = match std::fs::write(&path, &self.report) {
                            Ok(()) => format!("Отчёт сохранён: {}", path.display()),
                            Err(e) => format!("Ошибка: {e}"),
                        };
                    }
                }
                if ui.add_enabled(!busy && self.apk.is_some(), egui::Button::new("Экспорт текстов EN")).clicked() {
                    if let (Some(path), Some(folder)) = (self.apk.clone(), rfd::FileDialog::new().pick_folder()) {
                        self.start(ctx, path, Some(folder), Operation::Export, None);
                    }
                }
                if ui.add_enabled(!busy && self.apk.is_some(), egui::Button::new("Собрать тестовый APK")).on_hover_text("Пересборка, выравнивание и подпись локальным ключом").clicked() {
                    if let Some(path) = self.apk.clone() {
                        if let Some(translations) = rfd::FileDialog::new().set_title("Папка JSON-переводов").pick_folder() {
                            if let Some(folder) = rfd::FileDialog::new().set_title("Папка для нового APK").pick_folder() {
                                self.start(ctx, path, Some(folder), Operation::Patch, Some(translations));
                            }
                        }
                    }
                }
                if ui.add_enabled(!busy, egui::Button::new("Подписать готовый APK")).on_hover_text("Выбрать уже пересобранный APK; оригинал не изменяется").clicked() {
                    if let Some(path) = rfd::FileDialog::new().set_title("Выберите готовый неподписанный APK").add_filter("Android APK", &["apk"]).pick_file() {
                        if let Some(folder) = rfd::FileDialog::new().set_title("Папка подписанного APK").pick_folder() {
                            self.start(ctx, path, Some(folder), Operation::Sign, None);
                        }
                    }
                }
                if ui.add_enabled(!busy && self.apk.is_some(), egui::Button::new("Поиск локализации")).clicked() {
                    if let (Some(path), Some(folder)) = (self.apk.clone(), rfd::FileDialog::new().pick_folder()) {
                        self.start(ctx, path, Some(folder), Operation::Locate, None);
                    }
                }
                if ui.add_enabled(!busy && self.apk.is_some() && !self.report.is_empty(), egui::Button::new("Извлечь ресурсы")).clicked() {
                    if let (Some(path), Some(folder)) = (self.apk.clone(), rfd::FileDialog::new().pick_folder()) {
                        self.start(ctx, path, Some(folder), Operation::Extract, None);
                    }
                }
            });
            if let Some(path) = &self.apk {
                ui.label(path.display().to_string());
            } else {
                ui.label("Выбери оригинальный APK. Он останется неизменным.");
            }
            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if busy {
                        ui.spinner();
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                    ui.label(&self.status);
                });
                if busy {
                    let state = self.progress.lock().map(|s| s.clone()).unwrap_or_default();
                    ui.label(if state.operation.is_empty() { "Подготовка..." } else { &state.operation });
                    if state.total > 0 {
                        let fraction = (state.done as f64 / state.total as f64).clamp(0.0, 1.0) as f32;
                        ui.add(egui::ProgressBar::new(fraction).desired_width(ui.available_width()).show_percentage());
                    } else {
                        ui.small("Выполняется операция без измеримого объёма");
                    }
                }
            });
            ui.separator();
            if self.report.is_empty() {
                ui.label("Здесь появятся структура APK, заголовки NPK, проверка шрифтов и список файлов.");
            } else {
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    let mut text = self.report.as_str();
                    ui.add(egui::TextEdit::multiline(&mut text)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY)
                        .desired_rows(24)
                        .code_editor());
                });
            }
        });
    }
}
