use eframe::egui::{self, *};
use image::{GrayImage, Luma, imageops};
use std::process::Command;

pub const WHITE: Color32 = Color32::from_gray(245);
pub const MUTED: Color32 = Color32::from_gray(173);
pub const INK: Color32 = Color32::from_gray(12);
const EDGE: Color32 = Color32::from_rgba_premultiplied(34, 34, 34, 34);

pub fn install(ctx: &Context) -> TextureHandle {
    // Keep bundled defaults when fontconfig is absent. Include Japanese title glyphs
    // in both normal labels and monospace paths when a matching font is installed.
    let mut fonts = FontDefinitions::default();
    for (pattern, family) in [
        ("sans-serif", FontFamily::Proportional),
        ("monospace", FontFamily::Monospace),
        ("sans-serif:lang=ja", FontFamily::Proportional),
    ] {
        let Ok(output) = Command::new("fc-match")
            .args(["-f", "%{file}\n%{index}", pattern])
            .output()
        else {
            continue;
        };
        let result = String::from_utf8_lossy(&output.stdout);
        let Some((path, index)) = result.split_once('\n') else {
            continue;
        };
        if fonts.font_data.contains_key(path) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut data = FontData::from_owned(bytes);
        data.index = index.parse().unwrap_or(0);
        if data.as_ref().is_empty() {
            continue;
        }
        fonts.font_data.insert(path.into(), data.into());
        if pattern.ends_with("ja") {
            for names in fonts.families.values_mut() {
                names.push(path.into());
            }
        } else {
            fonts
                .families
                .get_mut(&family)
                .unwrap()
                .insert(0, path.into());
        }
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(Theme::Dark);
    ctx.style_mut(|style| {
        style.visuals = Visuals::dark();
        style.animation_time = 0.16;
        style.spacing.item_spacing = vec2(10., 10.);
        style.spacing.interact_size.y = 32.;
        style.spacing.button_padding = vec2(12., 7.);
        for (kind, size) in [
            (TextStyle::Heading, 26.),
            (TextStyle::Body, 15.),
            (TextStyle::Button, 14.),
            (TextStyle::Small, 12.),
        ] {
            style.text_styles.insert(kind, FontId::proportional(size));
        }
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(14.));
        let v = &mut style.visuals;
        v.panel_fill = Color32::TRANSPARENT;
        v.window_fill = Color32::from_gray(25);
        v.extreme_bg_color = INK;
        v.faint_bg_color = Color32::from_white_alpha(12);
        v.selection.bg_fill = Color32::from_gray(85);
        v.selection.stroke = Stroke::new(1., WHITE);
        v.hyperlink_color = WHITE;
        v.warn_fg_color = WHITE;
        v.error_fg_color = WHITE;
        v.text_cursor.stroke.color = WHITE;
        let w = &mut v.widgets;
        for (widget, level) in [
            (&mut w.noninteractive, 20),
            (&mut w.inactive, 44),
            (&mut w.hovered, 62),
            (&mut w.active, 76),
            (&mut w.open, 56),
        ] {
            widget.corner_radius = CornerRadius::same(9);
            widget.bg_fill = Color32::from_gray(level);
            widget.weak_bg_fill = widget.bg_fill;
            widget.bg_stroke = Stroke::new(1., if level > 55 { WHITE } else { EDGE });
            widget.fg_stroke.color = WHITE;
        }
    });
    // Blur a small light field once. Panels alpha-blend over it at native DPI.
    let light = GrayImage::from_fn(320, 200, |x, y| {
        let (x, y) = (x as f32 / 320., y as f32 / 200.);
        let ribbon = (x + 0.32 * y - 0.97 - 0.14 * (5. * y).sin()).abs();
        let halo = ((x - 0.04).powi(2) + (y - 1.15).powi(2)).sqrt();
        Luma([(7. + 95. * (-ribbon * 24.).exp() + 52. * (-halo * 4.).exp()) as u8])
    });
    let blurred = imageops::blur(&light, 12.);
    ctx.load_texture(
        "frost",
        ColorImage::from_gray([320, 200], blurred.as_raw()),
        TextureOptions::LINEAR,
    )
}

pub fn glass(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(26, 26, 26, 184))
        .stroke((1., EDGE))
        .corner_radius(16)
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            content(ui);
        });
}

pub fn caption(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).monospace().size(12.).color(MUTED));
}

pub fn headline(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(19.).strong());
}

pub fn primary(label: &str) -> Button<'_> {
    Button::new(RichText::new(label).color(INK).strong()).fill(WHITE)
}

pub fn report(ui: &mut Ui, text: &str) {
    if !text.is_empty() {
        ui.add(
            Label::new(RichText::new(text).monospace())
                .selectable(true)
                .wrap(),
        );
    }
}

pub fn nav(ui: &mut Ui, index: usize, title: &str, selected: bool) -> bool {
    let id = ui.make_persistent_id(("nav", index));
    let blend = ui.ctx().animate_bool_responsive(id, selected);
    let (area, response) = ui.allocate_exact_size(vec2(ui.available_width(), 42.), Sense::click());
    response
        .widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, title));
    let base = if response.hovered() { 51. } else { 21. };
    let gray = |from: f32, to: f32| Color32::from_gray(egui::lerp(from..=to, blend) as u8);
    let p = ui.painter();
    p.rect_filled(area, 11, gray(base, 245.));
    if response.has_focus() {
        p.rect_stroke(area.expand(2.), 12, (1., WHITE), StrokeKind::Outside);
    }
    p.text(
        area.left_center() + vec2(13., 0.),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(15.),
        gray(220., 10.),
    );
    p.text(
        area.right_center() - vec2(13., 0.),
        Align2::RIGHT_CENTER,
        format!("{:02}", index + 1),
        FontId::monospace(12.),
        gray(155., 68.),
    );
    response
        .on_hover_text(format!("Ctrl+{}", index + 1))
        .clicked()
}

pub fn mark(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(32.), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    p.circle_stroke(c, 14., (1.8, WHITE));
    p.circle_stroke(c, 8., (1., MUTED));
    p.circle_filled(c, 2.8, WHITE);
    p.line_segment([c + vec2(1., 6.), c + vec2(13., 12.)], (2., WHITE));
}
