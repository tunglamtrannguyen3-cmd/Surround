#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
use std::{
    any::Any,
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuId, MenuItem},
};

const WINDOW_WIDTH: f32 = 280.0;
const WINDOW_HEIGHT: f32 = 275.0;
const VALID_EXTS: &[&str] = &["mp3", "wav", "ogg", "flac"];
const APP_ICON_BYTES: &[u8] = include_bytes!("../assets/icon.png");

struct TrayIds {
    show: MenuId,
    quit: MenuId,
}

fn load_rgba_icon() -> Result<(Vec<u8>, u32, u32), Box<dyn std::error::Error + Send + Sync>> {
    let img = image::load_from_memory(APP_ICON_BYTES)?.to_rgba8();
    let (width, height) = img.dimensions();
    Ok((img.into_raw(), width, height))
}

fn load_egui_icon() -> Result<egui::IconData, Box<dyn std::error::Error + Send + Sync>> {
    let (rgba, width, height) = load_rgba_icon()?;
    Ok(egui::IconData {
        rgba,
        width,
        height,
    })
}

fn load_tray_icon() -> Result<Icon, Box<dyn std::error::Error + Send + Sync>> {
    let (rgba, width, height) = load_rgba_icon()?;
    Ok(Icon::from_rgba(rgba, width, height)?)
}

fn get_music_dir() -> PathBuf {
    let slash_dir = PathBuf::from("/surround");
    if slash_dir.is_dir() {
        return slash_dir;
    }

    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("surround")
}

fn ensure_music_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join("DROP_MUSIC_HERE.txt"),
            "Drop .mp3, .wav, .ogg, or .flac files here",
        )?;
    }
    Ok(())
}

fn scan_tracks(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut tracks: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|ext| VALID_EXTS.contains(&ext.to_lowercase().as_str()))
                    .unwrap_or(false)
        })
        .collect();

    tracks.sort();
    tracks
}

fn pseudo_random_index(len: usize, current: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(1);
    let candidate = (nanos ^ (current.wrapping_mul(2654435761))) % len;
    if candidate == current {
        (current + 1) % len
    } else {
        candidate
    }
}

fn play_track(
    player: &Player,
    tracks: &[PathBuf],
    idx: usize,
) -> Result<Option<Duration>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(path) = tracks.get(idx) else {
        return Ok(None);
    };

    let file = File::open(path)?;
    let source = Decoder::new(BufReader::new(file))?;
    let duration = source.total_duration();
    player.stop();
    player.append(source);
    player.play();
    Ok(duration)
}

fn build_tray_icon() -> Result<(TrayIcon, TrayIds), Box<dyn std::error::Error + Send + Sync>> {
    let menu = Menu::new();
    let show_item = MenuItem::new("Show Surround", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let ids = TrayIds {
        show: show_item.id().clone(),
        quit: quit_item.id().clone(),
    };

    menu.append(&show_item)?;
    menu.append(&quit_item)?;

    let icon = load_tray_icon()?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Surround")
        .with_icon(icon)
        .build()?;

    Ok((tray, ids))
}

fn setup_tray() -> Result<(Option<TrayIcon>, TrayIds), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let (tx, rx) = mpsc::channel::<Result<TrayIds, String>>();
        std::thread::spawn(move || {
            if let Err(err) = gtk::init() {
                let _ = tx.send(Err(format!("Failed to initialize GTK: {err}")));
                return;
            }

            match build_tray_icon() {
                Ok((tray, ids)) => {
                    let _ = tx.send(Ok(ids));
                    // Keep `tray` alive while the GTK event loop runs.
                    let _keep_tray_alive = tray;
                    gtk::main();
                }
                Err(err) => {
                    let _ = tx.send(Err(format!("Failed to build tray icon: {err}")));
                }
            }
        });

        let ids = rx.recv()??;
        Ok((None, ids))
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let (tray, ids) = build_tray_icon()?;
        Ok((Some(tray), ids))
    }
}

struct SurroundApp {
    _stream_handle: Box<dyn Any>,
    _tray: Option<TrayIcon>,
    tray_ids: TrayIds,
    force_quit: bool,
    player: Player,
    music_dir: PathBuf,
    tracks: Vec<PathBuf>,
    current_idx: usize,
    current_duration: Option<Duration>,
    timeline_secs: f32,
    dragging_timeline: bool,
    search_query: String,
    last_scan: Instant,
    shuffle: bool,
    repeat_one: bool,
    volume: f32,
    status_msg: Option<String>,
}

impl SurroundApp {
    fn new(
        _cc: &eframe::CreationContext<'_>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let music_dir = get_music_dir();
        ensure_music_dir(&music_dir)?;

        let (tray, tray_ids) = setup_tray()?;

        let stream_handle = DeviceSinkBuilder::open_default_sink()?;
        let player = Player::connect_new(stream_handle.mixer());
        let volume = 0.8;
        player.set_volume(volume);

        let tracks = scan_tracks(&music_dir);
        let mut status_msg = None;
        let current_duration = if !tracks.is_empty() {
            match play_track(&player, &tracks, 0) {
                Ok(dur) => dur,
                Err(err) => {
                    status_msg = Some(format!("Err: {err}"));
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            _stream_handle: Box::new(stream_handle),
            _tray: tray,
            tray_ids,
            force_quit: false,
            player,
            music_dir,
            tracks,
            current_idx: 0,
            current_duration,
            timeline_secs: 0.0,
            dragging_timeline: false,
            search_query: String::new(),
            last_scan: Instant::now(),
            shuffle: false,
            repeat_one: false,
            volume,
            status_msg,
        })
    }

    fn handle_tray_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.tray_ids.show {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if event.id == self.tray_ids.quit {
                self.force_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn sync_state(&mut self) {
        if self.last_scan.elapsed() >= Duration::from_secs(2) {
            let active_path = self.tracks.get(self.current_idx).cloned();
            self.tracks = scan_tracks(&self.music_dir);

            if let Some(active) = active_path {
                if let Some(new_idx) = self.tracks.iter().position(|p| p == &active) {
                    self.current_idx = new_idx;
                } else if !self.tracks.is_empty() {
                    self.current_idx = self.current_idx.min(self.tracks.len() - 1);
                } else {
                    self.current_idx = 0;
                    self.current_duration = None;
                }
            } else {
                self.current_idx = 0;
            }

            self.last_scan = Instant::now();
        }

        if !self.tracks.is_empty() && self.player.empty() {
            if self.repeat_one {
                let idx = self.current_idx;
                self.play_index(idx);
            } else {
                self.next_track();
            }
            return;
        }

        if !self.dragging_timeline {
            self.timeline_secs = self.player.get_pos().as_secs_f32();
        }
    }

    fn toggle_play_pause(&self) {
        if self.player.is_paused() {
            self.player.play();
        } else {
            self.player.pause();
        }
    }

    fn play_index(&mut self, idx: usize) {
        if idx < self.tracks.len() {
            self.current_idx = idx;
            match play_track(&self.player, &self.tracks, self.current_idx) {
                Ok(dur) => {
                    self.current_duration = dur;
                    self.status_msg = None;
                }
                Err(err) => {
                    self.current_duration = None;
                    self.status_msg = Some(format!("Err: {err}"));
                }
            }
            self.timeline_secs = 0.0;
        }
    }

    fn next_track(&mut self) {
        if !self.tracks.is_empty() {
            let next = if self.shuffle {
                pseudo_random_index(self.tracks.len(), self.current_idx)
            } else {
                (self.current_idx + 1) % self.tracks.len()
            };
            self.play_index(next);
        }
    }

    fn prev_track(&mut self) {
        if !self.tracks.is_empty() {
            let prev = if self.shuffle {
                pseudo_random_index(self.tracks.len(), self.current_idx)
            } else if self.current_idx == 0 {
                self.tracks.len() - 1
            } else {
                self.current_idx - 1
            };
            self.play_index(prev);
        }
    }
}

impl eframe::App for SurroundApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_tray_events(&ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.force_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.search_query.clear();
        }

        self.sync_state();
        ctx.request_repaint_after(Duration::from_millis(150));

        egui::CentralPanel::default().show(ui, |panel_ui| {
            panel_ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("SURROUND")
                        .monospace()
                        .strong()
                        .color(egui::Color32::from_rgb(0, 210, 165)),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(egui::RichText::new("Hide").monospace()).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }

                    let rep_text = if self.repeat_one { "1x" } else { "All" };
                    if ui
                        .selectable_label(self.repeat_one, egui::RichText::new(rep_text).monospace())
                        .clicked()
                    {
                        self.repeat_one = !self.repeat_one;
                    }

                    if ui
                        .selectable_label(self.shuffle, egui::RichText::new("Shf").monospace())
                        .clicked()
                    {
                        self.shuffle = !self.shuffle;
                    }
                });
            });

            panel_ui.horizontal(|ui| {
                if ui.button(egui::RichText::new("|<").monospace()).clicked() {
                    self.prev_track();
                }

                let toggle_label = if self.player.is_paused() {
                    "Play"
                } else {
                    "Pause"
                };
                if ui
                    .button(egui::RichText::new(toggle_label).monospace())
                    .clicked()
                {
                    self.toggle_play_pause();
                }

                if ui
                    .button(egui::RichText::new(">|").monospace())
                    .clicked()
                {
                    self.next_track();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{}%", (self.volume * 100.0).round() as u32))
                            .monospace()
                            .small(),
                    );
                    let vol_slider = egui::Slider::new(&mut self.volume, 0.0..=1.0)
                        .show_value(false)
                        .trailing_fill(true);
                    if ui.add_sized(egui::vec2(65.0, 16.0), vol_slider).changed() {
                        self.player.set_volume(self.volume);
                    }
                });
            });

            panel_ui.separator();

            panel_ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY)
                    .hint_text("search song... (Esc clears)"),
            );

            panel_ui.add_space(4.0);

            let query = self.search_query.to_lowercase();
            let mut clicked_idx = None;

            egui::ScrollArea::vertical()
                .max_height(105.0)
                .show(panel_ui, |ui| {
                    if self.tracks.is_empty() {
                        ui.label(
                            egui::RichText::new("No songs found")
                                .monospace()
                                .color(egui::Color32::GRAY),
                        );
                    }

                    for (i, path) in self.tracks.iter().enumerate() {
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        if !name.to_lowercase().contains(&query) {
                            continue;
                        }

                        let is_current = i == self.current_idx;
                        let prefix = if is_current { "> " } else { "  " };
                        let label = egui::RichText::new(format!("{prefix}{name}"))
                            .monospace()
                            .color(if is_current {
                                egui::Color32::from_rgb(0, 230, 180)
                            } else {
                                egui::Color32::LIGHT_GRAY
                            });

                        if ui.selectable_label(is_current, label).clicked() {
                            clicked_idx = Some(i);
                        }
                    }
                });

            if let Some(idx) = clicked_idx {
                self.play_index(idx);
            }

            panel_ui.add_space(4.0);
            panel_ui.separator();

            let max_secs = self
                .current_duration
                .map(|d| d.as_secs_f32().max(1.0))
                .unwrap_or_else(|| self.timeline_secs.max(120.0));

            if self.timeline_secs > max_secs {
                self.timeline_secs = max_secs;
            }

            let slider = egui::Slider::new(&mut self.timeline_secs, 0.0..=max_secs)
                .show_value(false)
                .trailing_fill(true);

            let resp = panel_ui.add_sized(egui::vec2(panel_ui.available_width(), 20.0), slider);

            if resp.drag_started() {
                self.dragging_timeline = true;
            }

            if resp.dragged() || resp.clicked() {
                let target = Duration::from_secs_f32(self.timeline_secs.max(0.0));
                let _ = self.player.try_seek(target);
            }

            if resp.drag_stopped() {
                self.dragging_timeline = false;
                let target = Duration::from_secs_f32(self.timeline_secs.max(0.0));
                let _ = self.player.try_seek(target);
            }

            let cur_secs = self.timeline_secs as u64;
            let total_text = self
                .current_duration
                .map(|d| format!("{:02}:{:02}", d.as_secs() / 60, d.as_secs() % 60))
                .unwrap_or_else(|| "--:--".to_string());

            panel_ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{:02}:{:02} / {total_text}",
                        cur_secs / 60,
                        cur_secs % 60
                    ))
                    .monospace()
                    .color(egui::Color32::from_rgb(0, 210, 165)),
                );

                if let Some(err) = &self.status_msg {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(err)
                                .monospace()
                                .small()
                                .color(egui::Color32::LIGHT_RED),
                        );
                    });
                }
            });
        });
    }
}

fn run_window() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let egui_icon = load_egui_icon()?;

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
            .with_resizable(false)
            .with_icon(Arc::new(egui_icon)),
        ..Default::default()
    };

    eframe::run_native(
        "Surround",
        options,
        Box::new(|cc| Ok(Box::new(SurroundApp::new(cc)?))),
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_window()
}