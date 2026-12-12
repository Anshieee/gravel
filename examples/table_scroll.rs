//! Isolated reproduction of the wide-table overflow in the transcript.
//! The app draws a user bubble as: horizontal -> add_space(pad) -> Frame ->
//! set_width -> markdown. A horizontal ScrollArea dropped inside that
//! horizontal layout is what widened the transcript. Four candidate
//! containers run in the identical nesting; the one whose card stays inside
//! the column and whose transcript column stays inside the window wins.
use egui::{vec2, Align, Color32, Layout};

const WINDOW: f32 = 1000.0;
const SIDEBAR: f32 = 240.0;
const INSET: f32 = 55.0;
const CELL: f32 = 300.0; // 3 cells = 900px, wider than the column on purpose

fn table(ui: &mut egui::Ui, id: &str) {
    egui::Grid::new(id).min_col_width(CELL).spacing([16.0, 8.0]).show(ui, |ui| {
        for h in ["col a", "col b", "col c"] {
            ui.label(egui::RichText::new(h).strong());
        }
        ui.end_row();
        for r in 0..3 {
            for c in 0..3 {
                ui.label(format!("row {r} cell {c} - a deliberately long cell"));
            }
            ui.end_row();
        }
    });
}

struct Ex { printed: bool, variant: usize, fix_scroll: bool }

impl Ex {
    /// The app's user bubble, with the table container under test.
    fn bubble(&mut self, ui: &mut egui::Ui, variant: usize) {
        let bubble_w = 578.0f32.min(ui.available_width());
        let pad = (ui.available_width() - bubble_w).max(0.0);
        let print = !self.printed;
        ui.horizontal(|ui| {
            ui.add_space(pad);
            egui::Frame::new()
                .fill(Color32::from_gray(238))
                .corner_radius(egui::CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    let inner_w = bubble_w - 28.0;
                    ui.set_width(inner_w);
                    ui.label("before the table");
                    match variant {
                        0 => {
                            let o = egui::ScrollArea::horizontal()
                                .id_salt("v0").max_width(inner_w)
                                .show(ui, |ui| table(ui, "t0"));
                            if print { eprintln!("v0 scroll inner={:?} content={:?}", o.inner_rect, o.content_size); }
                        }
                        1 => {
                            let o = egui::ScrollArea::horizontal()
                                .id_salt("v1").auto_shrink([false, true]).max_width(inner_w)
                                .show(ui, |ui| table(ui, "t1"));
                            if print { eprintln!("v1 scroll inner={:?} content={:?}", o.inner_rect, o.content_size); }
                        }
                        2 => {
                            ui.allocate_ui_with_layout(vec2(inner_w, 0.0), Layout::top_down(Align::Min), |ui| {
                                ui.set_max_width(inner_w);
                                let o = egui::ScrollArea::horizontal()
                                    .id_salt("v2").auto_shrink([false, true]).max_width(inner_w)
                                    .show(ui, |ui| table(ui, "t2"));
                                if print { eprintln!("v2 scroll inner={:?} content={:?}", o.inner_rect, o.content_size); }
                            });
                        }
                        4 => {
                            ui.set_max_width(inner_w);
                            let o = egui::ScrollArea::horizontal()
                                .id_salt("v4").auto_shrink([false, true])
                                .show(ui, |ui| table(ui, "t4"));
                            if print { eprintln!("v4 scroll inner={:?} content={:?}", o.inner_rect, o.content_size); }
                        }
                        5 => {
                            ui.set_max_width(inner_w);
                            table(ui, "t5");
                        }
                        _ => {
                            ui.allocate_ui(vec2(inner_w, 0.0), |ui| {
                                ui.set_min_width(inner_w);
                                ui.set_max_width(inner_w);
                                let o = egui::ScrollArea::horizontal()
                                    .id_salt("v3").auto_shrink([false, true])
                                    .show(ui, |ui| table(ui, "t3"));
                                if print { eprintln!("v3 scroll inner={:?} content={:?}", o.inner_rect, o.content_size); }
                            });
                        }
                    }
                    ui.label("after the table");
                    if print {
                        eprintln!("v{variant} frame content right edge={:.1} (window {WINDOW})", ui.min_rect().right());
                    }
                });
        });
    }
}

impl egui_software_backend::App for Ex {
    fn ui(&mut self, ui: &mut egui::Ui, _b: &mut egui_software_backend::SoftwareBackend) {
        let mut picked = None;
        ui.horizontal_top(|ui| {
            ui.allocate_ui(vec2(SIDEBAR, ui.available_height()), |ui| {
                egui::Frame::new().fill(Color32::from_gray(244)).inner_margin(12.0).show(ui, |ui| {
                    ui.set_min_height(ui.available_height());
                    ui.label("sidebar 240");
                    ui.colored_label(Color32::from_rgb(216, 78, 27), "accent");
                    ui.separator();
                    for i in 0..4 {
                        if ui.selectable_label(self.variant == i, format!("variant {i}")).clicked() {
                            picked = Some(i);
                        }
                    }
                });
            });
            ui.vertical(|ui| {
                let col = ui.available_width() - INSET * 2.0;
                ui.add_space(INSET / 2.0);
                ui.horizontal(|ui| { ui.add_space(INSET); ui.label("transcript column"); });
                let print = !self.printed;
                egui::ScrollArea::vertical().id_salt("transcript").auto_shrink([!self.fix_scroll, true]).show(ui, |ui| {
                    ui.horizontal(|ui| { ui.add_space(INSET); });
                    ui.allocate_ui_with_layout(vec2(col, 0.0), Layout::top_down(Align::Min), |ui| {
                        ui.set_max_width(col);
                        ui.label(format!("variant {}", self.variant));
                        self.bubble(ui, self.variant);
                        ui.label("Here is the same content rendered back, plus a short reply.");
                    });
                    if print {
                        eprintln!("transcript column width={:.1} right edge={:.1} (window {WINDOW})", ui.min_rect().width(), ui.min_rect().right());
                    }
                });
            });
        });
        self.printed = true;
    }
}

fn main() {
    let mut settings = egui_software_backend::SoftwareBackendAppConfiguration::new();
    settings.viewport_builder = egui::ViewportBuilder::default()
        .with_title("table-scroll")
        .with_inner_size(vec2(WINDOW, 820.0));
    let v: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(0);
    let fix = std::env::args().nth(2).map(|a| a == "fix").unwrap_or(false);
    eprintln!("running variant {v}");
    let _ = egui_software_backend::run_app_with_software_backend(settings, move |_ctx| Ex { printed: false, variant: v, fix_scroll: fix });
}
