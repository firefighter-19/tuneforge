//! Slice 26: GUI-обёртка над dump-rom-can + OBD-II peek-ecu-info.
//!
//! Состоит из двух **модальных окон** (egui-Window-ы поверх центрального
//! редактора):
//!
//! - **`Read ROM from ECU…`** — мульти-фаза:
//!   1. *Prep* — инструкции, кнопка `Start`
//!   2. *Running* — progress-bar для каждой фазы, real-time лог
//!   3. *Done* — кнопка `Save As…` + `Open in editor`
//!   4. *Error* — текст + `Close`
//!
//! - **`View ECU Info…`** — quick OBD-II опрос (VIN, CVN, ROM-ID,
//!   supported-PIDs-bitmap). Run → Done одной кнопкой.
//!
//! Работает только под feature `ecu-tools` (тянет `tuneforge-kernel`,
//! GPL-3.0). По умолчанию GUI остаётся под GPL-2.0+.
//!
//! USB-доступ требует **`sudo`** на macOS — Tactrix через libusb hard-claim.
//! Если запуск без root → `Error` с prominent инструкцией.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use tuneforge_io::tactrix::{find_tactrix, TactrixDeviceInfo};
use tuneforge_kernel::dtc_db::dtc_lookup;
use tuneforge_kernel::orchestrator::{
    clear_dtcs, dump_rom_via_can, peek_ecu_info, read_dtcs, read_freeze_frame, DtcReport,
    DumpProgress, EcuInfo, FreezeFrame,
};

/// Pre-flight check для Tactrix: enumerate USB через `find_tactrix()`
/// (без sudo, list-only). Кешируется при открытии модала, refresh-ится
/// по кнопке `🔄 Refresh`. Disable-ит Start если устройство не видно.
#[derive(Debug, Clone)]
enum Preflight {
    NotFound,
    /// Найден и удалось прочитать string-descriptors → готов к работе.
    Found(TactrixDeviceInfo),
    /// Найден но string-descriptors не прочитались — обычно signal что
    /// open() уже не пускает = вероятно нужен sudo для следующего шага.
    FoundButLocked(TactrixDeviceInfo),
    UsbError(String),
}

impl Preflight {
    /// `true` если устройство видно (Start-button можно разрешить).
    fn detected(&self) -> bool {
        matches!(self, Preflight::Found(_) | Preflight::FoundButLocked(_))
    }
}

/// Маркеры progress для UI (производное от [`DumpProgress`]).
#[derive(Default, Debug, Clone)]
struct DumpUiState {
    obdii_done: bool,
    sec_access_done: bool,
    kernel_upload_pct: f32,
    dump_done: usize,
    dump_total: usize,
    dump_rate_bps: f64,
    vin: Option<String>,
    cvn: Option<String>,
    log_lines: Vec<String>,
}

impl DumpUiState {
    fn apply(&mut self, ev: &DumpProgress) {
        match ev {
            DumpProgress::PhaseAObdiiWake { .. } => {
                self.log_lines
                    .push("Phase A: OBD-II Mode 01 PID 00 ok".into());
            }
            DumpProgress::PhaseAVin { vin_raw } => {
                // Reply: `49 02 <01> <17 ASCII>` — strip 3-байт префикс.
                if vin_raw.len() >= 20 {
                    self.vin = Some(
                        vin_raw[3..20]
                            .iter()
                            .map(|&b| {
                                if (0x20..0x7F).contains(&b) {
                                    b as char
                                } else {
                                    '.'
                                }
                            })
                            .collect(),
                    );
                }
                self.log_lines.push(format!(
                    "Phase A: VIN = {}",
                    self.vin.as_deref().unwrap_or("?")
                ));
            }
            DumpProgress::PhaseACvn { cvn_raw } => {
                if cvn_raw.len() >= 7 {
                    self.cvn = Some(format!(
                        "{:02X} {:02X} {:02X} {:02X}",
                        cvn_raw[3], cvn_raw[4], cvn_raw[5], cvn_raw[6]
                    ));
                }
                self.log_lines.push(format!(
                    "Phase A: CVN = {}",
                    self.cvn.as_deref().unwrap_or("?")
                ));
                self.obdii_done = true;
            }
            DumpProgress::PhaseBExtSession => {
                self.log_lines.push("Phase B: ExtendedDiagSession ✓".into());
            }
            DumpProgress::PhaseBSeed { seed } => {
                self.log_lines.push(format!(
                    "Phase B: seed {:02X} {:02X} {:02X} {:02X}",
                    seed[0], seed[1], seed[2], seed[3]
                ));
            }
            DumpProgress::PhaseBKey { key } => {
                self.log_lines.push(format!(
                    "Phase B: key {:02X} {:02X} {:02X} {:02X}",
                    key[0], key[1], key[2], key[3]
                ));
            }
            DumpProgress::PhaseBGranted => {
                self.log_lines
                    .push("Phase B: SecurityAccess granted ✓".into());
                self.sec_access_done = true;
            }
            DumpProgress::PhaseBProgSession => {
                self.log_lines.push("Phase B: ProgrammingSession ✓".into());
            }
            DumpProgress::PhaseCUploadStart { total_bytes } => {
                self.log_lines
                    .push(format!("Phase C: uploading kernel ({total_bytes} bytes)…"));
            }
            DumpProgress::PhaseCUploadDone { elapsed_secs } => {
                self.kernel_upload_pct = 1.0;
                self.log_lines
                    .push(format!("Phase C: kernel uploaded in {elapsed_secs:.2}s"));
            }
            DumpProgress::PhaseDBanner { banner } => {
                self.log_lines
                    .push(format!("Phase D: kernel banner = {banner:?}"));
            }
            DumpProgress::PhaseEReadStart { total, .. } => {
                self.dump_total = *total;
                self.log_lines
                    .push(format!("Phase E: reading {total} bytes…"));
            }
            DumpProgress::PhaseEReadProgress {
                done,
                total,
                rate_bps,
            } => {
                self.dump_done = *done;
                self.dump_total = *total;
                self.dump_rate_bps = *rate_bps;
            }
            DumpProgress::PhaseEDone {
                bytes_dumped,
                elapsed_secs,
            } => {
                self.log_lines.push(format!(
                    "Phase E: {bytes_dumped} bytes in {elapsed_secs:.1}s ✓"
                ));
            }
        }
    }

    fn dump_pct(&self) -> f32 {
        if self.dump_total == 0 {
            0.0
        } else {
            self.dump_done as f32 / self.dump_total as f32
        }
    }
}

enum WorkerEvent {
    Info(EcuInfo, [u8; 5]),
    Progress(DumpProgress),
    Dumped(Vec<u8>),
    DtcResult(DtcReport),
    /// Mode 0x04 ClearDTC completed успешно. UI должен авто-re-read чтобы
    /// показать что коды реально ушли (или вернулись если underlying fault
    /// persists).
    DtcCleared,
    FreezeResult(FreezeFrame),
    Failed(String),
}

struct Worker {
    rx: mpsc::Receiver<WorkerEvent>,
    handle: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    fn poll(&mut self) -> Vec<WorkerEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            events.push(ev);
        }
        events
    }

    fn shutdown(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Default)]
enum ReadRomState {
    #[default]
    Prep,
    Running(DumpUiState),
    Done {
        bytes: Vec<u8>,
        ui_state: DumpUiState,
    },
    Error(String),
}

#[derive(Default)]
enum ViewInfoState {
    #[default]
    Prep,
    Running,
    Done {
        info: EcuInfo,
        rom_id_hex: String,
    },
    Error(String),
}

#[derive(Default)]
enum DtcState {
    #[default]
    Prep,
    Running,
    Done(DtcReport),
    /// User clicked «Clear DTCs» в Done-state. Inline confirmation: показываем
    /// предупреждение и Yes/Cancel. Yes → переход в `Clearing`, Cancel → назад в `Done`.
    ConfirmClear(DtcReport),
    Clearing,
    Error(String),
}

#[derive(Default)]
enum FreezeState {
    #[default]
    Prep,
    Running,
    Done(FreezeFrame),
    Error(String),
}

/// Отложенные UI-actions — устанавливаются button-handler-ами **внутри**
/// render-closure, applied **после** match-а (чтобы не было двойного borrow
/// `self` при переходе между state-ами).
#[derive(Debug, Clone, Copy)]
enum PendingAction {
    ReReadDtcs,
    ConfirmClear,
    DoClear,
    CancelClear,
}

pub struct EcuToolsPanel {
    pub show_read_rom: bool,
    pub show_view_info: bool,
    pub show_dtc: bool,
    pub show_freeze: bool,
    read_rom_state: ReadRomState,
    view_info_state: ViewInfoState,
    dtc_state: DtcState,
    freeze_state: FreezeState,
    pending_action: Option<PendingAction>,
    worker: Option<Worker>,
    preflight: Option<Preflight>,
}

impl Default for EcuToolsPanel {
    fn default() -> Self {
        Self {
            show_read_rom: false,
            show_view_info: false,
            show_dtc: false,
            show_freeze: false,
            read_rom_state: ReadRomState::Prep,
            view_info_state: ViewInfoState::Prep,
            dtc_state: DtcState::Prep,
            freeze_state: FreezeState::Prep,
            pending_action: None,
            worker: None,
            preflight: None,
        }
    }
}

impl EcuToolsPanel {
    /// Открыть окно «Read ROM» (reset state + preflight scan).
    pub fn open_read_rom(&mut self) {
        self.show_read_rom = true;
        self.read_rom_state = ReadRomState::Prep;
        self.refresh_preflight();
    }

    /// Открыть окно «View ECU Info» (reset state + preflight scan).
    pub fn open_view_info(&mut self) {
        self.show_view_info = true;
        self.view_info_state = ViewInfoState::Prep;
        self.refresh_preflight();
    }

    /// Открыть окно «Read DTCs» (reset state + preflight scan).
    pub fn open_dtc(&mut self) {
        self.show_dtc = true;
        self.dtc_state = DtcState::Prep;
        self.refresh_preflight();
    }

    /// Открыть окно «Read Freeze Frame» (reset state + preflight scan).
    pub fn open_freeze(&mut self) {
        self.show_freeze = true;
        self.freeze_state = FreezeState::Prep;
        self.refresh_preflight();
    }

    /// Cканировать USB и обновить статус Tactrix-устройства.
    fn refresh_preflight(&mut self) {
        self.preflight = Some(match find_tactrix() {
            Err(e) => Preflight::UsbError(format!("{e}")),
            Ok(devs) => match devs.into_iter().next() {
                None => Preflight::NotFound,
                Some(d) if d.manufacturer.is_none() && d.product.is_none() => {
                    Preflight::FoundButLocked(d)
                }
                Some(d) => Preflight::Found(d),
            },
        });
    }

    /// Отрисовать status-strip про Tactrix (+ кнопка Refresh).
    /// Возвращает `true` если устройство обнаружено (Start можно разрешить).
    fn render_preflight_strip(&mut self, ui: &mut egui::Ui) -> bool {
        let detected = self.preflight.as_ref().is_some_and(Preflight::detected);
        ui.horizontal(|ui| match &self.preflight {
            None => {
                ui.spinner();
                ui.label("Checking USB…");
            }
            Some(Preflight::NotFound) => {
                ui.colored_label(egui::Color32::RED, "❌ Tactrix not detected on USB");
                ui.label("→ plug the cable in and click 🔄");
            }
            Some(Preflight::Found(d)) => {
                let serial = d.serial.as_deref().unwrap_or("?");
                ui.colored_label(
                    egui::Color32::from_rgb(0, 180, 0),
                    format!(
                        "✅ Tactrix bus={:03} addr={:03}  serial={}",
                        d.bus_number, d.address, serial
                    ),
                );
            }
            Some(Preflight::FoundButLocked(d)) => {
                ui.colored_label(
                    egui::Color32::YELLOW,
                    format!(
                        "⚠️  Tactrix bus={:03} addr={:03} found, but string descriptors are unreadable",
                        d.bus_number, d.address
                    ),
                );
                ui.label("(most likely sudo is required for USB-claim)");
            }
            Some(Preflight::UsbError(msg)) => {
                ui.colored_label(egui::Color32::RED, "❌ USB error:");
                ui.label(msg);
            }
        });
        ui.horizontal(|ui| {
            if ui.button("🔄 Refresh").clicked() {
                self.refresh_preflight();
            }
        });
        detected
    }

    /// Главный entry — называется из `App::update`. Рисует оба окна если
    /// открыты, drain-ит worker-events каждый frame.
    pub fn ui(&mut self, ctx: &egui::Context) {
        // Drain worker events first
        if let Some(w) = self.worker.as_mut() {
            let events = w.poll();
            for ev in events {
                self.apply_worker_event(ev);
            }
        }

        // Если рабочий thread есть — requested repaint каждые ~100мс
        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        self.render_view_info_window(ctx);
        self.render_read_rom_window(ctx);
        self.render_dtc_window(ctx);
        self.render_freeze_window(ctx);
    }

    fn apply_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::Info(info, rom_id) => {
                self.view_info_state = ViewInfoState::Done {
                    info,
                    rom_id_hex: format!(
                        "{:02X} {:02X} {:02X} {:02X} {:02X}",
                        rom_id[0], rom_id[1], rom_id[2], rom_id[3], rom_id[4]
                    ),
                };
                self.worker = None;
            }
            WorkerEvent::Progress(dp) => {
                if let ReadRomState::Running(ui) = &mut self.read_rom_state {
                    ui.apply(&dp);
                }
            }
            WorkerEvent::Dumped(bytes) => {
                let prev_ui = match std::mem::take(&mut self.read_rom_state) {
                    ReadRomState::Running(ui) => ui,
                    _ => DumpUiState::default(),
                };
                self.read_rom_state = ReadRomState::Done {
                    bytes,
                    ui_state: prev_ui,
                };
                self.worker = None;
            }
            WorkerEvent::DtcResult(report) => {
                self.dtc_state = DtcState::Done(report);
                self.worker = None;
            }
            WorkerEvent::DtcCleared => {
                // Очищено — автоматически re-read чтобы показать актуальное состояние.
                self.worker = None;
                self.start_dtc_worker();
            }
            WorkerEvent::FreezeResult(ff) => {
                self.freeze_state = FreezeState::Done(ff);
                self.worker = None;
            }
            WorkerEvent::Failed(msg) => {
                // Кладём ошибку в активное окно
                if matches!(self.read_rom_state, ReadRomState::Running(_)) {
                    self.read_rom_state = ReadRomState::Error(msg);
                } else if matches!(self.view_info_state, ViewInfoState::Running) {
                    self.view_info_state = ViewInfoState::Error(msg);
                } else if matches!(self.dtc_state, DtcState::Running | DtcState::Clearing) {
                    self.dtc_state = DtcState::Error(msg);
                } else if matches!(self.freeze_state, FreezeState::Running) {
                    self.freeze_state = FreezeState::Error(msg);
                }
                self.worker = None;
            }
        }
    }

    fn render_view_info_window(&mut self, ctx: &egui::Context) {
        if !self.show_view_info {
            return;
        }
        let mut open = self.show_view_info;
        egui::Window::new("View ECU Info")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                // Always render Tactrix preflight strip at top.
                let detected = self.render_preflight_strip(ui);
                ui.separator();
                match &self.view_info_state {
                    ViewInfoState::Prep => {
                        ui.label("Query ECU via OBD-II (Mode 01/09).");
                        ui.label("• Tactrix Openport 2.0 plugged into OBD-II");
                        ui.label("• Ignition ON (engine doesn't need to run)");
                        ui.add_space(8.0);
                        let btn = ui.add_enabled(detected, egui::Button::new("▶ Start"));
                        if btn.clicked() {
                            self.start_view_info_worker();
                        }
                    }
                    ViewInfoState::Running => {
                        ui.spinner();
                        ui.label("Querying ECU…");
                    }
                    ViewInfoState::Done { info, rom_id_hex } => {
                        ui.heading("ECU Info");
                        ui.separator();
                        ui.label(format!(
                            "VIN:    {}",
                            info.vin.as_deref().unwrap_or("(not reported)")
                        ));
                        ui.label(format!(
                            "CVN:    {}",
                            info.cvn.map_or_else(
                                || "(not reported)".into(),
                                |c| format!("{:02X} {:02X} {:02X} {:02X}", c[0], c[1], c[2], c[3])
                            )
                        ));
                        ui.label(format!("ROM ID: {rom_id_hex}"));
                        ui.label(format!(
                            "Supported PIDs (01-20): 0x{:08X} ({} PIDs)",
                            info.mode01_supported_bitmap,
                            info.mode01_supported_bitmap.count_ones()
                        ));
                    }
                    ViewInfoState::Error(msg) => {
                        ui.colored_label(egui::Color32::RED, "Error:");
                        ui.label(msg);
                        if msg.contains("Access")
                            || msg.contains("denied")
                            || msg.contains("permission")
                        {
                            ui.add_space(6.0);
                            ui.colored_label(
                                egui::Color32::YELLOW,
                                "Tactrix requires root for USB-bulk. Run the GUI with sudo:",
                            );
                            ui.code("sudo cargo run -p tuneforge-gui --features ecu-tools");
                        }
                    }
                }
            });
        self.show_view_info = open;
        if !self.show_view_info {
            if let Some(w) = self.worker.as_mut() {
                w.shutdown();
            }
            self.worker = None;
        }
    }

    fn render_read_rom_window(&mut self, ctx: &egui::Context) {
        if !self.show_read_rom {
            return;
        }
        let mut open = self.show_read_rom;
        egui::Window::new("Read ROM from ECU")
            .open(&mut open)
            .resizable(true)
            .default_width(520.0)
            .collapsible(false)
            .show(ctx, |ui| self.render_read_rom_content(ui));
        self.show_read_rom = open;
        if !self.show_read_rom {
            if let Some(w) = self.worker.as_mut() {
                w.shutdown();
            }
            self.worker = None;
        }
    }

    fn render_read_rom_content(&mut self, ui: &mut egui::Ui) {
        // Note: `take` чтобы избежать двойного borrow при переходах состояний.
        let state = std::mem::take(&mut self.read_rom_state);
        let next = match state {
            ReadRomState::Prep => self.render_prep(ui),
            ReadRomState::Running(ui_state) => self.render_running(ui, ui_state),
            ReadRomState::Done { bytes, ui_state } => self.render_done(ui, bytes, ui_state),
            ReadRomState::Error(msg) => self.render_error(ui, msg),
        };
        self.read_rom_state = next;
    }

    fn render_prep(&mut self, ui: &mut egui::Ui) -> ReadRomState {
        ui.heading("Read ROM via UDS-over-CAN");
        ui.separator();
        let detected = self.render_preflight_strip(ui);
        ui.separator();
        ui.label("Before starting, verify:");
        ui.label("  1. Tactrix Openport 2.0 is plugged into OBD-II");
        ui.label("  2. Ignition is ON (do NOT start the engine)");
        ui.label("  3. Vehicle is stationary, minimal electrical load");
        ui.label("  4. GUI was launched with sudo (USB-bulk requires root on macOS)");
        ui.add_space(6.0);
        ui.label("Process takes ~45 seconds. During the dump:");
        ui.label("  • ECU enters programming-mode (engine cannot be started)");
        ui.label("  • When done — turn ignition OFF, wait 10s, then ON again");
        ui.add_space(10.0);
        let btn = ui.add_enabled(detected, egui::Button::new("▶ Start"));
        if btn.clicked() {
            self.start_read_rom_worker();
            return ReadRomState::Running(DumpUiState::default());
        }
        ReadRomState::Prep
    }

    fn render_running(&mut self, ui: &mut egui::Ui, mut state: DumpUiState) -> ReadRomState {
        ui.heading("Dumping…");
        ui.separator();

        // Phase indicators
        ui.label(format!(
            "Phase A (OBD-II identify): {}",
            if state.obdii_done {
                "✓"
            } else {
                "running…"
            }
        ));
        ui.label(format!(
            "Phase B (SecurityAccess): {}",
            if state.sec_access_done {
                "✓"
            } else if state.obdii_done {
                "running…"
            } else {
                "—"
            }
        ));

        ui.label(format!(
            "Phase C (kernel upload): {}%",
            (state.kernel_upload_pct * 100.0) as i32
        ));
        if state.sec_access_done {
            ui.add(
                egui::ProgressBar::new(state.kernel_upload_pct)
                    .show_percentage()
                    .animate(state.kernel_upload_pct < 1.0),
            );
        }

        let pct = state.dump_pct();
        ui.label(format!(
            "Phase E (ROM dump): {}/{} bytes — {:.0} B/s",
            state.dump_done, state.dump_total, state.dump_rate_bps
        ));
        if state.dump_total > 0 {
            ui.add(
                egui::ProgressBar::new(pct)
                    .show_percentage()
                    .animate(pct < 1.0),
            );
        }

        ui.add_space(8.0);
        ui.collapsing("Log", |ui| {
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &state.log_lines {
                        ui.monospace(line);
                    }
                });
        });

        if state.log_lines.len() > 500 {
            // bound memory if dump runs long
            state.log_lines.drain(..state.log_lines.len() - 500);
        }
        ReadRomState::Running(state)
    }

    fn render_done(
        &mut self,
        ui: &mut egui::Ui,
        bytes: Vec<u8>,
        ui_state: DumpUiState,
    ) -> ReadRomState {
        ui.heading("✅ Done");
        ui.separator();
        ui.label(format!("Dumped {} bytes from ECU.", bytes.len()));
        if let Some(vin) = &ui_state.vin {
            ui.label(format!("VIN: {vin}"));
        }
        if let Some(cvn) = &ui_state.cvn {
            ui.label(format!("CVN: {cvn}"));
        }
        ui.add_space(10.0);
        ui.label("⚠️  Don't forget to:");
        ui.label("  • Turn ignition OFF");
        ui.label("  • Wait 10 seconds (ECU outputs reset)");
        ui.label("  • Turn ignition ON again to exit programming-mode");
        ui.add_space(8.0);
        if ui.button("💾 Save As…").clicked() {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("ROM image", &["bin", "rom"])
                .set_file_name("ecu-dump.bin")
                .save_file()
            {
                if let Err(e) = std::fs::write(&path, &bytes) {
                    return ReadRomState::Error(format!("Save failed: {e}"));
                }
                tracing::info!(
                    bytes = bytes.len(),
                    path = %path.display(),
                    "ECU dump saved"
                );
                return ReadRomState::Done { bytes, ui_state };
            }
        }
        if ui.button("Close").clicked() {
            self.show_read_rom = false;
            return ReadRomState::Prep;
        }
        ReadRomState::Done { bytes, ui_state }
    }

    fn render_error(&mut self, ui: &mut egui::Ui, msg: String) -> ReadRomState {
        ui.heading("❌ Failed");
        ui.separator();
        ui.colored_label(egui::Color32::RED, &msg);

        let is_permission =
            msg.contains("Access") || msg.contains("permission") || msg.contains("denied");
        if is_permission {
            ui.add_space(6.0);
            ui.colored_label(
                egui::Color32::YELLOW,
                "USB-bulk access to Tactrix requires root on macOS.",
            );
            ui.label("Launch the GUI like this:");
            ui.code("sudo cargo run -p tuneforge-gui --features ecu-tools");
        }

        ui.add_space(10.0);
        if ui.button("Retry").clicked() {
            return ReadRomState::Prep;
        }
        if ui.button("Close").clicked() {
            self.show_read_rom = false;
            return ReadRomState::Prep;
        }
        ReadRomState::Error(msg)
    }

    fn render_dtc_window(&mut self, ctx: &egui::Context) {
        if !self.show_dtc {
            return;
        }
        let mut open = self.show_dtc;
        egui::Window::new("Read DTCs (OBD-II Mode 03/07/0A)")
            .open(&mut open)
            .resizable(true)
            .default_width(420.0)
            .collapsible(false)
            .show(ctx, |ui| {
                let detected = self.render_preflight_strip(ui);
                ui.separator();
                let state = std::mem::take(&mut self.dtc_state);
                let next = match state {
                    DtcState::Prep => {
                        ui.label("Read DTC codes (Diagnostic Trouble Codes):");
                        ui.label(
                            "  • Mode 0x03 — Stored (confirmed) codes, these light up the MIL",
                        );
                        ui.label("  • Mode 0x07 — Pending codes (single fault events)");
                        ui.label("  • Mode 0x0A — Permanent (ECU remembers across clear)");
                        ui.add_space(8.0);
                        ui.label("Read-only — no changes to the ECU.");
                        ui.add_space(6.0);
                        let btn = ui.add_enabled(detected, egui::Button::new("▶ Read DTCs"));
                        if btn.clicked() {
                            self.start_dtc_worker();
                            DtcState::Running
                        } else {
                            DtcState::Prep
                        }
                    }
                    DtcState::Running => {
                        ui.spinner();
                        ui.label("Reading codes…");
                        DtcState::Running
                    }
                    DtcState::Done(report) => {
                        render_dtc_section(ui, "Stored (MIL)", &report.stored, true);
                        ui.add_space(6.0);
                        render_dtc_section(ui, "Pending", &report.pending, false);
                        ui.add_space(6.0);
                        render_permanent_section(ui, report.permanent.as_deref());
                        ui.add_space(10.0);
                        let total = report.stored.len()
                            + report.pending.len()
                            + report.permanent.as_ref().map_or(0, Vec::len);
                        if total == 0 {
                            ui.colored_label(
                                egui::Color32::from_rgb(0, 180, 0),
                                "✅ No DTCs reported by ECU.",
                            );
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("🔄 Re-read").clicked() {
                                self.pending_action = Some(PendingAction::ReReadDtcs);
                            }
                            // Clear-кнопка enabled только если есть что чистить
                            // (хотя clear_dtcs работает и на 0 кодов, но UX-смысла нет).
                            let any_codes = total > 0;
                            if ui
                                .add_enabled(any_codes, egui::Button::new("🗑 Clear DTCs"))
                                .on_hover_text(
                                    "Mode 0x04: clears Stored + Pending + Freeze Frame.\n\
                                     Permanent DTCs (Mode 0x0A) are not erased — they only\n\
                                     clear after passing drive-cycle readiness tests.",
                                )
                                .clicked()
                            {
                                self.pending_action = Some(PendingAction::ConfirmClear);
                            }
                        });
                        // Apply pending action (читаем после render-а чтобы не двойным borrow).
                        match self.pending_action.take() {
                            Some(PendingAction::ReReadDtcs) => {
                                self.start_dtc_worker();
                                DtcState::Running
                            }
                            Some(PendingAction::ConfirmClear) => DtcState::ConfirmClear(report),
                            _ => DtcState::Done(report),
                        }
                    }
                    DtcState::ConfirmClear(report) => {
                        render_dtc_section(ui, "Stored (MIL)", &report.stored, true);
                        ui.add_space(6.0);
                        render_dtc_section(ui, "Pending", &report.pending, false);
                        ui.add_space(6.0);
                        render_permanent_section(ui, report.permanent.as_deref());
                        ui.add_space(10.0);
                        egui::Frame::group(ui.style())
                            .fill(egui::Color32::from_rgb(60, 50, 0))
                            .show(ui, |ui| {
                                ui.colored_label(
                                    egui::Color32::YELLOW,
                                    "⚠️  Clear DTCs (Mode 0x04) will:",
                                );
                                ui.label("  • Erase Stored + Pending DTCs from ECU memory");
                                ui.label("  • Reset the Freeze Frame snapshot");
                                ui.label("  • Reset O2-monitor / readiness flags");
                                ui.label("  • NOT erase Permanent DTCs (Mode 0x0A) —");
                                ui.label("    those only clear after several drive-cycles");
                                ui.add_space(4.0);
                                ui.colored_label(
                                    egui::Color32::LIGHT_GRAY,
                                    "Useful after physical repairs so the ECU relearns \
                                     trim/timing instead of relying on stale learned \
                                     corrections.",
                                );
                            });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new("✅ Yes, clear DTCs")
                                        .fill(egui::Color32::from_rgb(140, 80, 0)),
                                )
                                .clicked()
                            {
                                self.pending_action = Some(PendingAction::DoClear);
                            }
                            if ui.button("❌ Cancel").clicked() {
                                self.pending_action = Some(PendingAction::CancelClear);
                            }
                        });
                        match self.pending_action.take() {
                            Some(PendingAction::DoClear) => {
                                self.start_clear_dtcs_worker();
                                DtcState::Clearing
                            }
                            Some(PendingAction::CancelClear) => DtcState::Done(report),
                            _ => DtcState::ConfirmClear(report),
                        }
                    }
                    DtcState::Clearing => {
                        ui.spinner();
                        ui.label("Clearing DTCs (Mode 0x04)… (auto re-read after).");
                        DtcState::Clearing
                    }
                    DtcState::Error(msg) => {
                        ui.colored_label(egui::Color32::RED, "Error:");
                        ui.label(&msg);
                        ui.add_space(6.0);
                        if ui.button("Retry").clicked() {
                            DtcState::Prep
                        } else {
                            DtcState::Error(msg)
                        }
                    }
                };
                self.dtc_state = next;
            });
        self.show_dtc = open;
        if !self.show_dtc {
            if let Some(w) = self.worker.as_mut() {
                w.shutdown();
            }
            self.worker = None;
        }
    }

    fn start_dtc_worker(&mut self) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<WorkerEvent>();
        let handle = std::thread::Builder::new()
            .name("ecu-dtc-worker".into())
            .spawn(move || dtc_worker(tx, cancel_clone))
            .expect("spawn dtc worker");
        self.worker = Some(Worker {
            rx,
            handle: Some(handle),
            cancel,
        });
        self.dtc_state = DtcState::Running;
    }

    fn render_freeze_window(&mut self, ctx: &egui::Context) {
        if !self.show_freeze {
            return;
        }
        let mut open = self.show_freeze;
        egui::Window::new("Read Freeze Frame (OBD-II Mode 0x02)")
            .open(&mut open)
            .resizable(true)
            .default_width(500.0)
            .collapsible(false)
            .show(ctx, |ui| {
                let detected = self.render_preflight_strip(ui);
                ui.separator();
                let state = std::mem::take(&mut self.freeze_state);
                let next = match state {
                    FreezeState::Prep => {
                        ui.label("Read **Freeze Frame** — snapshot of all ECU parameters");
                        ui.label("**at the moment** the triggering DTC was captured.");
                        ui.add_space(6.0);
                        ui.label("Includes:");
                        ui.label("  • The DTC code that triggered the snapshot");
                        ui.label("  • RPM, MAP, Coolant, IAT, MAF, TPS at the fault moment");
                        ui.label("  • All Mode 01 PIDs the ECU supports in freeze frames");
                        ui.add_space(6.0);
                        ui.label("Read-only — no changes to the ECU.");
                        ui.add_space(8.0);
                        let btn = ui.add_enabled(detected, egui::Button::new("▶ Read Freeze Frame"));
                        if btn.clicked() {
                            self.start_freeze_worker();
                            FreezeState::Running
                        } else {
                            FreezeState::Prep
                        }
                    }
                    FreezeState::Running => {
                        ui.spinner();
                        ui.label("Reading freeze frame… (~3-5 seconds, ~10 PIDs polled)");
                        FreezeState::Running
                    }
                    FreezeState::Done(ff) => {
                        let has_dtc = ff.triggering_dtc.is_some();
                        if let Some(dtc) = &ff.triggering_dtc {
                            ui.label(egui::RichText::new("Triggering DTC:").strong());
                            ui.horizontal(|ui| {
                                ui.colored_label(
                                    egui::Color32::from_rgb(220, 60, 60),
                                    egui::RichText::new(format!("  {dtc}")).monospace(),
                                );
                                match dtc_lookup(dtc) {
                                    Some(d) => ui.label(format!("— {d}")),
                                    None => ui.weak("— (unknown code)"),
                                };
                            });
                        } else {
                            ui.colored_label(
                                egui::Color32::GRAY,
                                "ECU has no stored Freeze Frame — no stored DTC.",
                            );
                        }
                        if has_dtc {
                            ui.add_space(10.0);
                            ui.label(
                                egui::RichText::new("Parameter snapshot at fault moment:")
                                    .strong(),
                            );
                            ui.add_space(4.0);
                            if ff.values.is_empty() {
                                ui.weak(
                                    "  (ECU returned no parameters — Mode 02 is limited on this firmware)",
                                );
                            } else {
                                egui::Grid::new("freeze_grid")
                                    .num_columns(3)
                                    .spacing([12.0, 4.0])
                                    .show(ui, |ui| {
                                        for v in &ff.values {
                                            ui.monospace(format!("{}:", v.name));
                                            let txt = if v.value.abs() >= 100.0
                                                || v.value.fract().abs() < 0.005
                                            {
                                                format!("{:>8.0}", v.value)
                                            } else {
                                                format!("{:>8.2}", v.value)
                                            };
                                            ui.monospace(txt);
                                            ui.label(v.units);
                                            ui.end_row();
                                        }
                                    });
                            }
                        }
                        ui.add_space(10.0);
                        if ui.button("🔄 Re-read").clicked() {
                            self.start_freeze_worker();
                            FreezeState::Running
                        } else {
                            FreezeState::Done(ff)
                        }
                    }
                    FreezeState::Error(msg) => {
                        ui.colored_label(egui::Color32::RED, "Error:");
                        ui.label(&msg);
                        ui.add_space(6.0);
                        if ui.button("Retry").clicked() {
                            FreezeState::Prep
                        } else {
                            FreezeState::Error(msg)
                        }
                    }
                };
                self.freeze_state = next;
            });
        self.show_freeze = open;
        if !self.show_freeze {
            if let Some(w) = self.worker.as_mut() {
                w.shutdown();
            }
            self.worker = None;
        }
    }

    fn start_freeze_worker(&mut self) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<WorkerEvent>();
        let handle = std::thread::Builder::new()
            .name("ecu-freeze-worker".into())
            .spawn(move || freeze_worker(tx, cancel_clone))
            .expect("spawn freeze worker");
        self.worker = Some(Worker {
            rx,
            handle: Some(handle),
            cancel,
        });
        self.freeze_state = FreezeState::Running;
    }

    fn start_clear_dtcs_worker(&mut self) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<WorkerEvent>();
        let handle = std::thread::Builder::new()
            .name("ecu-clear-dtcs-worker".into())
            .spawn(move || clear_dtcs_worker(tx, cancel_clone))
            .expect("spawn clear-dtcs worker");
        self.worker = Some(Worker {
            rx,
            handle: Some(handle),
            cancel,
        });
        self.dtc_state = DtcState::Clearing;
    }

    fn start_view_info_worker(&mut self) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<WorkerEvent>();
        let handle = std::thread::Builder::new()
            .name("ecu-view-info-worker".into())
            .spawn(move || view_info_worker(tx, cancel_clone))
            .expect("spawn view-info worker");
        self.worker = Some(Worker {
            rx,
            handle: Some(handle),
            cancel,
        });
        self.view_info_state = ViewInfoState::Running;
    }

    fn start_read_rom_worker(&mut self) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<WorkerEvent>();
        let handle = std::thread::Builder::new()
            .name("ecu-read-rom-worker".into())
            .spawn(move || read_rom_worker(tx, cancel_clone))
            .expect("spawn read-rom worker");
        self.worker = Some(Worker {
            rx,
            handle: Some(handle),
            cancel,
        });
    }
}

fn render_dtc_section(ui: &mut egui::Ui, label: &str, codes: &[String], red: bool) {
    let color = if codes.is_empty() {
        egui::Color32::GRAY
    } else if red {
        egui::Color32::from_rgb(220, 60, 60)
    } else {
        egui::Color32::from_rgb(220, 160, 0)
    };
    ui.colored_label(color, format!("{label}: {} DTC(s)", codes.len()));
    if codes.is_empty() {
        ui.weak("  (none)");
    } else {
        for c in codes {
            ui.horizontal(|ui| {
                // Код моно-шрифтом + цвет — глаз сразу цепляется
                ui.monospace(egui::RichText::new(format!("  {c}")).color(color));
                // Описание обычным шрифтом справа
                match dtc_lookup(c) {
                    Some(desc) => ui.label(format!("— {desc}")),
                    None => ui.weak("— (unknown code; google or check OEM service manual)"),
                };
            });
        }
    }
}

fn render_permanent_section(ui: &mut egui::Ui, codes: Option<&[String]>) {
    match codes {
        Some(codes) => render_dtc_section(ui, "Permanent", codes, true),
        None => {
            ui.weak("Permanent: no reply (older ECUs do not support this mode)");
        }
    }
}

fn dtc_worker(tx: mpsc::Sender<WorkerEvent>, _cancel: Arc<AtomicBool>) {
    let timeout = Duration::from_millis(1500);
    let mut tr = match open_tactrix_can() {
        Ok(t) => t,
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("Tactrix open: {e}")));
            return;
        }
    };
    match read_dtcs(&mut tr, timeout) {
        Ok(report) => {
            let _ = tx.send(WorkerEvent::DtcResult(report));
        }
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("read_dtcs: {e}")));
        }
    }
}

fn freeze_worker(tx: mpsc::Sender<WorkerEvent>, _cancel: Arc<AtomicBool>) {
    // FF-чтение делает Mode 02 запросов ~12-15 → даём 3s timeout/запрос +
    // overall 30s headroom.
    let timeout = Duration::from_secs(2);
    let mut tr = match open_tactrix_can() {
        Ok(t) => t,
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("Tactrix open: {e}")));
            return;
        }
    };
    match read_freeze_frame(&mut tr, timeout) {
        Ok(ff) => {
            let _ = tx.send(WorkerEvent::FreezeResult(ff));
        }
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("read_freeze_frame: {e}")));
        }
    }
}

fn clear_dtcs_worker(tx: mpsc::Sender<WorkerEvent>, _cancel: Arc<AtomicBool>) {
    let timeout = Duration::from_millis(1500);
    let mut tr = match open_tactrix_can() {
        Ok(t) => t,
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("Tactrix open: {e}")));
            return;
        }
    };
    match clear_dtcs(&mut tr, timeout) {
        Ok(()) => {
            let _ = tx.send(WorkerEvent::DtcCleared);
        }
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("clear_dtcs: {e}")));
        }
    }
}

fn view_info_worker(tx: mpsc::Sender<WorkerEvent>, _cancel: Arc<AtomicBool>) {
    let timeout = Duration::from_secs(3);
    let mut tr = match open_tactrix_can() {
        Ok(t) => t,
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("Tactrix open: {e}")));
            return;
        }
    };
    let info = match peek_ecu_info(&mut tr, timeout) {
        Ok(i) => i,
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("peek_ecu_info: {e}")));
            return;
        }
    };
    // ROM-ID получим попозже — для MVP пустой
    let _ = tx.send(WorkerEvent::Info(info, [0; 5]));
}

fn read_rom_worker(tx: mpsc::Sender<WorkerEvent>, _cancel: Arc<AtomicBool>) {
    let timeout = Duration::from_secs(5);
    let mut tr = match open_tactrix_can() {
        Ok(t) => t,
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("Tactrix open: {e}")));
            return;
        }
    };
    let tx_for_cb = tx.clone();
    let result = dump_rom_via_can(
        &mut tr,
        0x000000,
        1024 * 1024, // SH7058 full 1 MiB
        2048,
        timeout,
        move |ev| {
            let _ = tx_for_cb.send(WorkerEvent::Progress(ev));
        },
    );
    match result {
        Ok(bytes) => {
            let _ = tx.send(WorkerEvent::Dumped(bytes));
        }
        Err(e) => {
            let _ = tx.send(WorkerEvent::Failed(format!("Dump failed: {e}")));
        }
    }
}

fn open_tactrix_can() -> anyhow::Result<tuneforge_io::tactrix::TactrixTransport> {
    use tuneforge_io::tactrix::{TactrixConfig, TactrixTransport};
    let cfg = TactrixConfig::iso15765_500k();
    let mut tr = TactrixTransport::open(&cfg)?;
    tr.set_can_flow_control_filter(0x7E8, 0x7E0)?;
    Ok(tr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything the closure draws, as plain text.
    fn drawn_text(mut draw: impl FnMut(&mut egui::Ui)) -> String {
        fn collect(shape: &egui::Shape, out: &mut String) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push_str(text.galley.text());
                    out.push('\n');
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        let output = egui::Context::default().run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| draw(ui));
        });
        let mut out = String::new();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn unanswered_permanent_codes_are_not_shown_as_zero() {
        let no_reply = drawn_text(|ui| render_permanent_section(ui, None));
        assert!(no_reply.contains("no reply"), "{no_reply}");
        assert!(!no_reply.contains("0 DTC(s)"), "{no_reply}");

        let none_stored = drawn_text(|ui| render_permanent_section(ui, Some(&[])));
        assert!(none_stored.contains("Permanent: 0 DTC(s)"), "{none_stored}");
    }
}
