use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle};
use std::sync::Arc;

pub const BG: Color32 = Color32::from_rgb(0x0d, 0x11, 0x17);
pub const DEEP: Color32 = Color32::from_rgb(0x0a, 0x0e, 0x14);
pub const PANEL: Color32 = Color32::from_rgb(0x16, 0x1b, 0x22);
pub const RAISED: Color32 = Color32::from_rgb(0x21, 0x26, 0x2d);
pub const LINE: Color32 = Color32::from_rgb(0x30, 0x36, 0x3d);
pub const TEXT: Color32 = Color32::from_rgb(0xe6, 0xed, 0xf3);
pub const DIM: Color32 = Color32::from_rgb(0x96, 0xa0, 0xab);
pub const GREEN: Color32 = Color32::from_rgb(0x6f, 0xdd, 0x78);
pub const BLUE: Color32 = Color32::from_rgb(0xa2, 0xc9, 0xff);
pub const PURPLE: Color32 = Color32::from_rgb(0xd3, 0xbb, 0xff);
pub const RED: Color32 = Color32::from_rgb(0xff, 0x8f, 0x86);
pub const AMBER: Color32 = Color32::from_rgb(0xe0, 0xa8, 0x36);

pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

/// Uses the fonts Windows already has. Without them egui's own are used.
fn fonts() -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_default().join("Fonts");
    let mut add = |family: FontFamily, name: &str, file: &str| {
        let Ok(data) = std::fs::read(dir.join(file)) else { return };
        defs.font_data.insert(name.into(), Arc::new(FontData::from_owned(data)));
        defs.families.entry(family).or_default().insert(0, name.into());
    };
    // Each one goes before the last, so the main one comes at the end.
    add(FontFamily::Proportional, "symbols", "seguisym.ttf");
    add(FontFamily::Proportional, "ui", "segoeui.ttf");
    add(FontFamily::Monospace, "mono", "consola.ttf");
    add(FontFamily::Monospace, "mono2", "CascadiaMono.ttf");
    let mut strong = defs.families[&FontFamily::Proportional].clone();
    if let Ok(data) = std::fs::read(dir.join("seguisb.ttf")) {
        defs.font_data.insert("semibold".into(), Arc::new(FontData::from_owned(data)));
        strong.insert(0, "semibold".into());
    }
    defs.families.insert(bold(), strong);
    defs
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(13.5)),
            (TextStyle::Button, FontId::proportional(13.0)),
            (TextStyle::Monospace, FontId::monospace(12.0)),
            (TextStyle::Heading, FontId::new(19.0, bold())),
        ]
        .into();
        style.spacing.item_spacing = [8.0, 5.0].into();
        style.spacing.button_padding = [9.0, 4.0].into();
        style.spacing.interact_size.y = 24.0;
        let v = &mut style.visuals;
        v.panel_fill = BG;
        v.window_fill = PANEL;
        v.extreme_bg_color = DEEP;
        v.faint_bg_color = Color32::from_rgb(0x12, 0x17, 0x1e);
        v.hyperlink_color = BLUE;
        v.warn_fg_color = AMBER;
        v.error_fg_color = RED;
        v.selection.bg_fill = Color32::from_rgb(0x1b, 0x2c, 0x44);
        v.selection.stroke = Stroke::new(1.0, TEXT);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        for (w, fill, line) in [
            (&mut v.widgets.inactive, RAISED, LINE),
            (&mut v.widgets.hovered, Color32::from_rgb(0x2d, 0x33, 0x3b), DIM),
            (&mut v.widgets.active, LINE, TEXT),
            (&mut v.widgets.open, RAISED, DIM),
        ] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.bg_stroke = Stroke::new(1.0, line);
            w.fg_stroke = Stroke::new(1.0, TEXT);
            w.corner_radius = CornerRadius::same(4);
            w.expansion = 0.0;
        }
    });
}
