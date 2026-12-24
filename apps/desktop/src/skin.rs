use eframe::egui::*;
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
        style.spacing.item_spacing = vec2(12., 12.);
        style.spacing.interact_size.y = 38.;
        style.spacing.menu_margin = Margin::same(18);
        style.visuals.menu_corner_radius = CornerRadius::same(16);
        style.spacing.button_padding = vec2(12., 7.);
        for (kind, size) in [
            (TextStyle::Heading, 26.),
            (TextStyle::Body, 16.),
            (TextStyle::Button, 15.),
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
        v.selection.stroke = Stroke::new(1_f32, WHITE);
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
            widget.bg_stroke = Stroke::new(1_f32, if level > 55 { WHITE } else { EDGE });
            widget.fg_stroke.color = WHITE;
        }
    });
    // Blur a small light field once. Panels alpha-blend over it at native DPI.
    let light = GrayImage::from_fn(320, 200, |x, y| {
        let (x, y) = (x as f32 / 320., y as f32 / 200.);
        let ribbon = (x + 0.32 * y - 0.97 - 0.14 * (5. * y).sin()).abs();
        let halo = ((x - 0.04).powi(2) + (y - 1.15).powi(2)).sqrt();
        Luma([(7. + 135. * (-ribbon * 24.).exp() + 52. * (-halo * 4.).exp()) as u8])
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
        .fill(Color32::from_rgba_unmultiplied(30, 30, 30, 181))
        .stroke((1., EDGE))
        .corner_radius(16)
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            content(ui);
        });
}

pub fn caption(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(15.).color(MUTED));
}

pub fn headline(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(20.).strong());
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Home,
    Library,
    Care,
    Settings,
    Drives,
    Wake,
    Search,
    Counts,
    Shield,
    Move,
    Add,
    Check,
    Alert,
    Folder,
}

pub fn icon(p: &Painter, c: Pos2, radius: f32, kind: Icon, color: Color32) {
    let point = |x: f32, y: f32| c + vec2(x, y) * (radius / 12.);
    let stroke = Stroke::new((radius / 7.).max(1.55), color);
    let line = |points: &[(f32, f32)]| {
        p.add(Shape::line(
            points.iter().map(|&(x, y)| point(x, y)).collect(),
            stroke,
        ));
    };
    let circle = |r: f32| {
        p.circle_stroke(c, r * radius / 12., stroke);
    };
    let rect = |x: f32, y: f32, w: f32, h: f32| {
        p.rect_stroke(
            Rect::from_min_size(point(x, y), vec2(w, h) * (radius / 12.)),
            3,
            stroke,
            StrokeKind::Middle,
        );
    };
    use Icon::*;
    match kind {
        Home => line(&[
            (-9., -1.),
            (0., -9.),
            (9., -1.),
            (9., 9.),
            (3., 9.),
            (3., 2.),
            (-3., 2.),
            (-3., 9.),
            (-9., 9.),
            (-9., -1.),
        ]),
        Library => {
            rect(-10., -8., 20., 15.);
            line(&[(-2., -4.), (4., 0.), (-2., 4.), (-2., -4.)]);
            line(&[(-6., 10.), (6., 10.)]);
        }
        Care => {
            circle(10.);
            line(&[
                (-10., 0.),
                (-5., 0.),
                (-2., -5.),
                (2., 5.),
                (5., 0.),
                (10., 0.),
            ]);
        }
        Settings => {
            circle(3.);
            circle(8.);
            for i in 0..8 {
                let v = Vec2::angled(i as f32 * std::f32::consts::FRAC_PI_4);
                p.line_segment(
                    [c + v * radius * 0.67, c + v * radius * 0.92],
                    Stroke::new(stroke.width * 1.6, color),
                );
            }
        }
        Drives => {
            rect(-10., 1., 20., 8.);
            line(&[(-10., 2.), (-7., -8.), (7., -8.), (10., 2.)]);
            line(&[(-6., 5.), (-3., 5.)]);
        }
        Wake => {
            line(&[(0., -10.), (0., 0.)]);
            let path = (0..=36)
                .map(|i| c + Vec2::angled(-0.93 + i as f32 * 0.139) * radius * 0.76)
                .collect();
            p.add(Shape::line(path, stroke));
        }
        Search => {
            p.circle_stroke(point(-2., -2.), radius * 0.61, stroke);
            line(&[(3., 3.), (10., 10.)]);
        }
        Counts => {
            for x in [-4., 3.] {
                line(&[(x + 2., -10.), (x - 1., 10.)]);
                line(&[(-9., x), (9., x)]);
            }
        }
        Shield => line(&[
            (0., -10.),
            (9., -6.),
            (8., 3.),
            (5., 7.),
            (0., 10.),
            (-5., 7.),
            (-8., 3.),
            (-9., -6.),
            (0., -10.),
        ]),
        Move => {
            line(&[(-9., -4.), (9., -4.), (4., -9.)]);
            line(&[(9., 4.), (-9., 4.), (-4., 9.)]);
        }
        Add => {
            line(&[(0., -8.), (0., 8.)]);
            line(&[(-8., 0.), (8., 0.)]);
        }
        Check => line(&[(-8., 0.), (-2., 6.), (9., -6.)]),
        Alert => {
            line(&[(0., -7.), (0., 2.)]);
            p.circle_filled(point(0., 6.), stroke.width * 0.7, color);
        }
        Folder => line(&[
            (-10., 8.),
            (-10., -8.),
            (-2., -8.),
            (1., -5.),
            (10., -5.),
            (10., 8.),
            (-10., 8.),
        ]),
    }
}

pub fn nav(ui: &mut Ui, label: &str, glyph: Icon, selected: bool, rail: bool) -> Response {
    let (r, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), if rail { 76. } else { 44. }),
        Sense::click(),
    );
    response.widget_info(|| {
        WidgetInfo::selected(
            WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    let t = ui
        .ctx()
        .animate_bool_responsive(response.id.with("current"), selected);
    let hover = ui
        .ctx()
        .animate_bool_responsive(response.id.with("hover"), response.hovered());
    let p = ui.painter();
    let fg = Color32::from_gray((178. + 77. * (hover + t).min(1.)) as u8);
    if rail {
        let c = r.center_top() + vec2(0., 26.);
        let tile = Rect::from_center_size(c, Vec2::splat(50.));
        p.rect_filled(
            tile,
            (25. - 10. * (t + hover).min(1.)) as u8,
            Color32::from_gray((35. + hover * 21. * (1. - t) + 207. * t) as u8),
        );
        if t > 0. {
            p.rect_filled(
                Rect::from_center_size(pos2(r.left(), c.y), vec2(6., 32. * t)),
                3,
                WHITE,
            );
        }
        icon(
            p,
            c,
            15.,
            glyph,
            Color32::from_gray((231. - 215. * t) as u8),
        );
        p.text(
            r.center_bottom() - vec2(0., 1.),
            Align2::CENTER_BOTTOM,
            label,
            FontId::proportional(13.),
            fg,
        );
    } else {
        p.rect_filled(
            r,
            10,
            Color32::from_white_alpha((15. * hover + 32. * t) as u8),
        );
        icon(p, r.left_center() + vec2(21., 0.), 11., glyph, fg);
        p.text(
            r.left_center() + vec2(43., 0.),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(16.),
            fg,
        );
    }
    if response.has_focus() {
        p.rect_stroke(r.shrink(1.), 10, (1., WHITE), StrokeKind::Inside);
    }
    response
}

pub fn symbol(ui: &mut Ui, kind: Icon) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(48.), Sense::hover());
    ui.painter()
        .circle_filled(r.center(), 24., Color32::from_white_alpha(22));
    icon(ui.painter(), r.center(), 14., kind, WHITE);
}

pub fn status(ui: &mut Ui, kind: Icon, title: &str, body: &str) {
    glass(ui, |ui| {
        ui.horizontal_top(|ui| {
            symbol(ui, kind);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.;
                ui.label(RichText::new(title).strong().size(24.));
                caption(ui, body);
            });
        });
    });
}

pub fn details(ui: &mut Ui, text: &str) {
    if !text.is_empty() {
        CollapsingHeader::new("Details")
            .id_salt(ui.next_auto_id())
            .show(ui, |ui| report(ui, text));
    }
}

pub fn problem(ui: &mut Ui, m: &crate::summary::Message) {
    glass(ui, |ui| {
        headline(ui, &m.title);
        ui.label(&m.body);
        details(ui, &m.details);
    });
}

pub fn help(ui: &mut Ui, text: &str) {
    let response = ui.button("?").on_hover_text(text);
    Popup::menu(&response).show(|ui| {
        ui.set_max_width(290.);
        ui.label(text);
    });
}
