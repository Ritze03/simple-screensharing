//! Drawing: the mockup's screens in egui, built from the client's theme and widget helpers.

use egui::{Align, Color32, Context, CornerRadius, Frame, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, pos2, vec2};

use crate::app::{App, Note, Screen};
use crate::backend::{Kind, Update};
use crate::i18n::t;
use crate::theme::{self, Weight, font};
use crate::widgets::{self, Btn, BtnKind, paint_icon, paint_text};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Act {
    Close,
    Install,
    Update,
    Repair,
    AskUninstall,
    Uninstall,
    Back,
    Retry,
    Copy,
    Launch,
    AskCancel,
    Keep,
    Stop,
    Wipe,
}

struct FBtn {
    label: String,
    kind: BtnKind,
    icon: Option<&'static str>,
    enabled: bool,
    tip: Option<String>,
    act: Act,
}

fn fb(label: &str, kind: BtnKind, act: Act) -> FBtn {
    FBtn { label: label.to_owned(), kind, icon: None, enabled: true, tip: None, act }
}

const BODY_PAD_X: f32 = 20.0;

pub fn draw(app: &mut App, ctx: &Context) {
    let mut act: Option<Act> = None;
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);

    // ---- header ----
    egui::TopBottomPanel::top("hd").exact_height(73.0).frame(Frame::new().fill(theme::PANEL_BASE)).show_separator_line(false).show(ctx, |ui| {
        let r = ui.max_rect();
        ui.painter().hline(r.x_range(), r.bottom() - 0.5, Stroke::new(1.0_f32, theme::DIVIDER));
        let tile = Rect::from_min_size(pos2(r.left() + BODY_PAD_X, r.top() + 14.0), vec2(44.0, 44.0));
        paint_tile(ui, tile);
        let x = tile.right() + 12.0;
        paint_text(ui, Rect::from_min_size(pos2(x, r.top() + 14.0), vec2(r.right() - x - 8.0, 24.0)), tr("app"), font(Weight::Bold, 18.0), theme::TEXT, Align::Min);
        let sub = header_sub(app);
        paint_text(ui, Rect::from_min_size(pos2(x, r.top() + 38.0), vec2(r.right() - x - 8.0, 20.0)), &sub, font(Weight::Regular, 13.0), theme::TEXT_DIM, Align::Min);
    });

    // ---- footer ----
    let (lead, trail) = footer(app);
    if !lead.is_empty() || !trail.is_empty() {
        egui::TopBottomPanel::bottom("ft").exact_height(65.0).frame(Frame::new().fill(theme::PANEL_BASE)).show_separator_line(false).show(ctx, |ui| {
            let r = ui.max_rect();
            ui.painter().hline(r.x_range(), r.top() + 0.5, Stroke::new(1.0_f32, theme::DIVIDER));
            let inner = Rect::from_x_y_ranges(r.left() + BODY_PAD_X..=r.right() - BODY_PAD_X, r.top() + 1.0..=r.bottom());
            let mut x = inner.right();
            for b in trail.iter().rev() {
                let btn = mk_btn(b);
                let w = btn.width(ui).max(96.0);
                let br = Rect::from_min_size(pos2(x - w, inner.center().y - 18.0), vec2(w, 36.0));
                x -= w + 8.0;
                if btn.show_sized(&mut ui.new_child(UiBuilder::new().max_rect(br)), w).clicked() {
                    act = Some(b.act);
                }
            }
            let mut x = inner.left();
            for b in &lead {
                let btn = mk_btn(b);
                let w = btn.width(ui).max(96.0);
                let br = Rect::from_min_size(pos2(x, inner.center().y - 18.0), vec2(w, 36.0));
                x += w + 8.0;
                if btn.show_sized(&mut ui.new_child(UiBuilder::new().max_rect(br)), w).clicked() {
                    act = Some(b.act);
                }
            }
        });
    }

    // ---- body ----
    egui::CentralPanel::default().frame(Frame::new().fill(theme::PANEL_BASE).inner_margin(Margin::symmetric(BODY_PAD_X as i8, 16))).show(ctx, |ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 12.0);
        match app.screen {
            Screen::Loading => big(ui, None, theme::ACCENT, &[(tr("sub.loading"), false)], true),
            Screen::Home => home(app, ui),
            Screen::Installed => installed(app, ui, &mut act),
            Screen::Prog => prog(app, ui),
            Screen::Done => done(app, ui),
            Screen::Fail => fail(app, ui),
            Screen::Running => big(ui, Some("desktop_windows"), theme::ACCENT_LIGHTER, &[(tr("run.title"), true), (tr("run.text"), false)], false),
            Screen::Space => space(app, ui),
            Screen::Ask => ask(app, ui),
            Screen::Removed => big(ui, Some("check_circle"), theme::SUCCESS, &[(tr("removed.title"), true), (tr("removed.text"), false), (tr("removed.kept"), false)], false),
        }
    });

    // ---- the stop question ----
    if app.screen == Screen::Prog && app.prog.modal {
        if let Some(a) = stop_dialog(app, ctx) {
            act = Some(a);
        }
    }

    // a note's own button
    if let Some(Act::Wipe) = act.take_if(|a| *a == Act::Wipe) {
        app.clean_downloads();
    }
    if let Some(a) = act.or_else(|| app.pending_act.take()) {
        apply(app, ctx, a);
    }
}

fn apply(app: &mut App, ctx: &Context, a: Act) {
    match a {
        Act::Close => app.closing = true,
        Act::Install => app.begin(Kind::Install),
        Act::Update => app.begin(Kind::Update),
        Act::Repair => app.begin(Kind::Repair),
        Act::AskUninstall => app.ask_uninstall(),
        Act::Uninstall => app.begin(Kind::Uninstall),
        Act::Back => app.back(),
        Act::Retry => app.retry(),
        Act::Copy => app.copy_log(ctx),
        Act::Launch => app.launch(),
        Act::AskCancel => app.ask_cancel(),
        Act::Keep => app.prog.modal = false,
        Act::Stop => app.stop(),
        Act::Wipe => app.clean_downloads(),
    }
}

fn mk_btn(b: &FBtn) -> Btn<'_> {
    let mut x = Btn::new(b.kind, &b.label).large().enabled(b.enabled);
    if let Some(i) = b.icon {
        x = x.icon(i);
    }
    if let Some(t) = &b.tip {
        x = x.tip(t);
    }
    x
}

fn header_sub(app: &App) -> String {
    let tr = |k| t(app.lang, k);
    match app.screen {
        Screen::Loading => tr("sub.loading").into(),
        Screen::Home => tr("sub.home").into(),
        Screen::Installed => match app.status.update {
            Update::Unchecked => tr("sub.checking").into(),
            Update::Yes => tr("sub.newversion").into(),
            Update::No => tr("sub.uptodate").into(),
            Update::Unknown => tr("sub.installed").into(),
        },
        Screen::Prog => match app.prog.kind {
            Kind::Uninstall => tr("sub.removing").into(),
            k => tr("sub.prog").replace("{verb}", tr(match k { Kind::Install => "verb.install", Kind::Update => "verb.update", _ => "verb.repair" })),
        },
        Screen::Done => tr("sub.done").into(),
        Screen::Fail | Screen::Running => tr(if app.status.installed { "sub.installed" } else { "sub.notinstalled" }).into(),
        Screen::Space => tr("sub.notinstalled").into(),
        Screen::Ask => tr("sub.ask").into(),
        Screen::Removed => tr("sub.notinstalled").into(),
    }
}

fn footer(app: &App) -> (Vec<FBtn>, Vec<FBtn>) {
    let tr = |k| t(app.lang, k);
    let s = |l: &str, k: BtnKind, a: Act| fb(l, k, a);
    match app.screen {
        Screen::Loading => (vec![], vec![]),
        Screen::Home => (vec![], vec![s(tr("btn.cancel"), BtnKind::Secondary, Act::Close), s(tr("btn.install"), BtnKind::Primary, Act::Install)]),
        Screen::Installed => {
            let upd = app.status.update == Update::Yes;
            (vec![], vec![s(tr("btn.close"), BtnKind::Secondary, Act::Close), s(tr("btn.start"), if upd { BtnKind::Secondary } else { BtnKind::Primary }, Act::Launch)])
        }
        Screen::Prog if app.prog.kind == Kind::Uninstall => (vec![], vec![]),
        Screen::Prog => {
            let mut c = s(tr("btn.cancel"), BtnKind::Secondary, Act::AskCancel);
            if app.prog.last_step() {
                c.enabled = false;
                c.tip = Some(tr("toolate").into());
            }
            (vec![], vec![c])
        }
        Screen::Done => {
            let mut st = s(tr("btn.start"), BtnKind::Primary, Act::Launch);
            st.icon = Some("play_arrow");
            (vec![], vec![s(tr("btn.close"), BtnKind::Secondary, Act::Close), st])
        }
        Screen::Fail => {
            let mut cp = s(if app.copied_at.is_some_and(|t| t.elapsed().as_millis() < 1500) { tr("btn.copied") } else { tr("btn.copy") }, BtnKind::Secondary, Act::Copy);
            cp.icon = Some("content_copy");
            (vec![cp], vec![s(tr("btn.back"), BtnKind::Secondary, Act::Back), s(tr("btn.tryagain"), BtnKind::Primary, Act::Retry)])
        }
        Screen::Running | Screen::Space => (vec![], vec![s(tr("btn.back"), BtnKind::Secondary, Act::Back), s(tr("btn.retry"), BtnKind::Primary, Act::Retry)]),
        Screen::Ask => (vec![], vec![s(tr("btn.back"), BtnKind::Secondary, Act::Back), s(tr("btn.uninstall"), BtnKind::DangerSolid, Act::Uninstall)]),
        Screen::Removed => (vec![], vec![s(tr("btn.again"), BtnKind::Secondary, Act::Back), s(tr("btn.close"), BtnKind::Primary, Act::Close)]),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Pieces
// ---------------------------------------------------------------------------------------------------------------------

fn paint_tile(ui: &Ui, r: Rect) {
    let p = ui.painter();
    let rad = CornerRadius::same(10);
    widgets::paint_gradient(p, r, rad, 180.0, Color32::from_rgb(0x1E, 0x21, 0x29), Color32::from_rgb(0x14, 0x16, 0x1B));
    p.rect_stroke(r, rad, Stroke::new(1.0_f32, Color32::from_white_alpha(20)), StrokeKind::Inside);
    widgets::paint_brand_mark(ui, Rect::from_min_size(pos2(r.left() + 8.0, r.top()), vec2(30.0, 44.0)), Color32::from_rgb(0x19, 0x1B, 0x21));
}

fn dim(s: &str, size: f32) -> RichText {
    RichText::new(s).font(font(Weight::Regular, size)).color(theme::TEXT_DIM).line_height(Some(18.0))
}

fn para(ui: &mut Ui, s: &str) {
    ui.add(egui::Label::new(dim(s, 13.0)).wrap());
}

fn card_frame<R>(ui: &mut Ui, gap: f32, f: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(theme::PANEL_RAISED)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::ROUNDING_WELL))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = gap;
            f(ui)
        })
        .inner
}

/// Text with bold parts, wrapped to `w`.
fn rich(parts: &[(&str, bool)], size: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for (txt, bold) in parts {
        job.append(
            txt,
            0.0,
            egui::TextFormat {
                font_id: font(if *bold { Weight::Bold } else { Weight::Regular }, size),
                color: if *bold { theme::TEXT } else { theme::TEXT_DIM },
                line_height: Some(18.0),
                ..Default::default()
            },
        );
    }
    job
}

/// Icon + label + value row of the "What it needs" card.
fn kv(ui: &mut Ui, icon: &str, k: &str, v: &str) {
    let w = ui.available_width();
    let vw = w - 18.0 - 8.0 - 96.0 - 8.0;
    let mut job = egui::text::LayoutJob::single_section(v.to_owned(), egui::TextFormat { font_id: font(Weight::Regular, 13.0), color: theme::TEXT, line_height: Some(18.0), ..Default::default() });
    job.wrap.max_width = vw;
    let g = ui.painter().layout_job(job);
    let h = g.size().y.max(18.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    paint_icon(ui, Rect::from_min_size(rect.min, vec2(18.0, 18.0)), icon, 18.0, theme::TEXT_DIM);
    paint_text(ui, Rect::from_min_size(pos2(rect.left() + 26.0, rect.top()), vec2(96.0, 18.0)), k, font(Weight::Regular, 13.0), theme::TEXT_DIM, Align::Min);
    ui.painter().galley(pos2(rect.left() + 26.0 + 96.0 + 8.0, rect.top()), g, theme::TEXT);
}

/// A note banner (`.bn`): neutral, warning or green.
fn note(ui: &mut Ui, tone: u8, icon: &str, text: &str, action: Option<&str>) -> bool {
    let w = ui.available_width();
    let (bg, border, fg, tf) = match tone {
        1 => (theme::HATCH_AMBER_STRONG, theme::HATCH_AMBER_BORDER, theme::WARNING, theme::WARNING),
        2 => (Color32::from_rgba_unmultiplied(80, 200, 120, 31), Color32::from_rgba_unmultiplied(80, 200, 120, 77), theme::SUCCESS, theme::TEXT),
        _ => (theme::ACCENT_CHIP_BG, theme::ACCENT_CHIP_BORDER, theme::ACCENT_LIGHTER, theme::TEXT),
    };
    let btn = action.map(Btn::secondary);
    let bw = btn.map(|b| b.width(ui) + 8.0).unwrap_or(0.0);
    let tw = (w - 24.0 - 18.0 - 8.0 - bw).max(10.0);
    let mut job = egui::text::LayoutJob::single_section(text.to_owned(), egui::TextFormat { font_id: font(Weight::Regular, 12.0), color: tf, line_height: Some(18.0), ..Default::default() });
    job.wrap.max_width = tw;
    let g = ui.painter().layout_job(job);
    let h = (g.size().y.max(32.0) + 16.0).max(50.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(theme::ROUNDING_MD), bg, Stroke::new(1.0_f32, border), StrokeKind::Inside);
    let inner = rect.shrink2(vec2(12.0, 8.0));
    paint_icon(ui, Rect::from_min_size(pos2(inner.left(), inner.center().y - 9.0), vec2(18.0, 18.0)), icon, 18.0, fg);
    ui.painter().galley(pos2(inner.left() + 26.0, inner.center().y - g.size().y / 2.0), g, tf);
    let mut clicked = false;
    if let Some(b) = btn {
        let w = b.width(ui);
        let br = Rect::from_min_size(pos2(inner.right() - w, inner.center().y - 16.0), vec2(w, 32.0));
        clicked = b.show_sized(&mut ui.new_child(UiBuilder::new().max_rect(br)), w).clicked();
    }
    clicked
}

fn spinner(ui: &Ui, c: egui::Pos2, size: f32, width: f32) {
    let time = ui.input(|i| i.time) as f32;
    let r = size / 2.0 - width / 2.0;
    let a0 = time * std::f32::consts::TAU;
    let pts: Vec<_> = (0..=24).map(|i| {
        let a = a0 + (i as f32 / 24.0) * std::f32::consts::TAU * 0.75;
        pos2(c.x + r * a.cos(), c.y + r * a.sin())
    }).collect();
    ui.painter().add(egui::Shape::line(pts, Stroke::new(width, theme::ACCENT)));
}

fn bar(ui: &mut Ui, frac: Option<f32>) {
    let w = ui.available_width() - 26.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
    let r = Rect::from_min_size(pos2(rect.left() + 26.0, rect.top()), vec2(w, 6.0));
    let p = ui.painter();
    let rad = CornerRadius::same(3);
    p.rect(r, rad, theme::PANEL_BASE, Stroke::new(1.0_f32, theme::INSET_BORDER), StrokeKind::Inside);
    let inner = r.shrink(1.0);
    let fill = match frac {
        Some(f) => Rect::from_min_size(inner.min, vec2(inner.width() * f.clamp(0.0, 1.0), inner.height())),
        None => {
            // a bar bouncing to and fro, like the mockup's
            let t = ui.input(|i| i.time) as f32 / 1.8;
            let ph = (t % 2.0).min(2.0 - t % 2.0);
            let bw = inner.width() * 0.28;
            Rect::from_min_size(pos2(inner.left() + (inner.width() - bw) * ph, inner.top()), vec2(bw, inner.height()))
        }
    };
    if fill.width() > 0.5 {
        widgets::paint_gradient(p, fill, CornerRadius::same(2), 90.0, theme::ACCENT_DEEP, theme::ACCENT);
    }
}

fn clock(s: u64) -> String {
    format!("{}:{:02}", s / 60, s % 60)
}

/// The big centred block (icon, bold title, paragraphs). `spin`: a spinner instead of an icon.
/// Runs `content` centred in the space that is left (egui has no vertical centring: it is laid out once unseen to measure it).
fn centered(ui: &mut Ui, content: impl Fn(&mut Ui)) {
    let area = Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), ui.available_height()));
    let layout = Layout::top_down(Align::Center);
    let measured = ui.scope_builder(UiBuilder::new().max_rect(area).layout(layout).invisible(), |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        content(ui);
    });
    let ch = measured.response.rect.height();
    let top = area.top() + ((area.height() - ch) / 2.0).max(0.0);
    ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_max(pos2(area.left(), top), area.max)).layout(layout), |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        content(ui);
    });
}

fn big(ui: &mut Ui, icon: Option<&str>, color: Color32, lines: &[(&str, bool)], spin: bool) {
    centered(ui, |ui| {
        if spin {
            let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
            spinner(ui, r.center(), 36.0, 3.0);
        }
        if let Some(i) = icon {
            ui.label(RichText::new(theme::icon(i)).font(theme::icon_font(48.0)).color(color));
        }
        ui.scope(|ui| {
            ui.set_max_width(380.0);
            for (i, (txt, bold)) in lines.iter().enumerate() {
                if *bold && i == 0 {
                    ui.label(RichText::new(*txt).font(font(Weight::Bold, 18.0)).color(theme::TEXT).line_height(Some(24.0)));
                } else {
                    ui.add(egui::Label::new(dim(txt, 13.0)).halign(Align::Center));
                }
            }
        });
    });
}

fn note_for(app: &App, ui: &mut Ui) -> bool {
    let tr = |k| t(app.lang, k);
    match app.note {
        Some(Note::StoppedInstall) => note(ui, 0, "info", tr("note.stopped.install"), Some(tr("btn.delete"))),
        Some(Note::StoppedOther) => note(ui, 0, "info", tr("note.stopped.other"), None),
        Some(Note::Wiped) => note(ui, 0, "info", tr("note.wiped"), None),
        Some(Note::Leftover(mb)) => note(ui, 0, "info", &tr("note.leftover").replace("{mb}", &mb.to_string()), Some(tr("btn.delete"))),
        None => false,
    }
}

fn shortcuts_card(app: &mut App, ui: &mut Ui, live: bool) {
    let lang = app.lang;
    let mut changed: Option<(usize, bool)> = None;
    card_frame(ui, 4.0, |ui| {
        widgets::heading(ui, t(lang, "shortcuts"), None, false);
        let right = ui.max_rect().right();
        ui.add_space(-1.0);
        for (i, key) in ["cb.desktop", "cb.start"].iter().enumerate() {
            let mut v = if i == 0 { app.want_desktop } else { app.want_start };
            let r = widgets::checkbox_enabled(ui, &mut v, t(lang, key), !app.busy() || !live);
            if live {
                if let Some(m) = app.sc_msg[i] {
                    paint_text(ui, Rect::from_x_y_ranges(r.rect.left()..=right - 8.0, r.rect.y_range()), t(lang, if m { "cb.added" } else { "cb.removed" }), font(Weight::Regular, 12.0), theme::TEXT_DIM, Align::Max);
                }
            }
            if r.changed() {
                changed = Some((i, v));
            }
        }
    });
    if let Some((i, v)) = changed {
        app.set_shortcut(i, v);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------------------------------------------------

fn home(app: &mut App, ui: &mut Ui) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    if app.note.is_some() {
        if note_for(app, ui) {
            app.pending_act = Some(Act::Wipe);
        }
    } else {
        para(ui, tr("home.intro"));
    }
    card_frame(ui, 8.0, |ui| {
        widgets::heading(ui, tr("home.needs"), None, false);
        kv(ui, "public", tr("k.download"), tr("v.download"));
        kv(ui, "desktop_windows", tr("k.disk"), tr("v.disk"));
        kv(ui, "sync", tr("k.time"), tr("v.time"));
    });
    shortcuts_card(app, ui, false);
    para(ui, tr("home.perm"));
}

fn installed(app: &mut App, ui: &mut Ui, act: &mut Option<Act>) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    if app.note.is_some() {
        note_for(app, ui);
    }
    let upd = app.status.update == Update::Yes;
    let busy = app.busy();
    // one button width for the three rows: 104 px, more when a word is longer (German "Deinstallieren")
    let bw = [tr("btn.update"), tr("btn.repair"), tr("btn.uninstall")].iter().map(|l| Btn::secondary(l).width(ui).ceil()).fold(104.0_f32, f32::max);
    card_frame(ui, 8.0, |ui| {
        let mut first = true;
        let mut row = |ui: &mut Ui, title: &str, desc: &str, label: &str, kind: BtnKind, a: Act| {
            if !first {
                ui.add_space(2.0);
                let r = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover()).0;
                ui.painter().hline(r.x_range(), r.center().y, Stroke::new(1.0_f32, theme::DIVIDER));
                ui.add_space(2.0);
            }
            first = false;
            let w = ui.available_width();
            let lw = w - bw - 12.0;
            let mut job = egui::text::LayoutJob::single_section(desc.to_owned(), egui::TextFormat { font_id: font(Weight::Regular, 12.0), color: theme::TEXT_DIM, line_height: Some(18.0), ..Default::default() });
            job.wrap.max_width = lw;
            let g = ui.painter().layout_job(job);
            let h = (18.0 + g.size().y).max(32.0);
            let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            paint_text(ui, Rect::from_min_size(rect.min, vec2(lw, 18.0)), title, font(Weight::Bold, 13.0), theme::TEXT, Align::Min);
            ui.painter().galley(pos2(rect.left(), rect.top() + 18.0), g, theme::TEXT_DIM);
            let br = Rect::from_min_size(pos2(rect.right() - bw, rect.center().y - 16.0), vec2(bw, 32.0));
            let b = Btn::new(kind, label).enabled(!busy);
            if b.show_sized(&mut ui.new_child(UiBuilder::new().max_rect(br)), bw).clicked() {
                *act = Some(a);
            }
        };
        if upd {
            row(ui, tr("act.update"), tr("act.update.d"), tr("btn.update"), BtnKind::Primary, Act::Update);
        }
        row(ui, tr("act.repair"), tr("act.repair.d"), tr("btn.repair"), BtnKind::Secondary, Act::Repair);
        row(ui, tr("act.uninstall"), tr("act.uninstall.d"), tr("btn.uninstall"), BtnKind::Danger, Act::AskUninstall);
    });
    shortcuts_card(app, ui, true);
}

fn step_names(app: &App) -> [&'static str; 5] {
    let l = app.lang;
    if app.prog.full {
        [t(l, "step.full.0"), t(l, "step.full.1"), t(l, "step.full.2"), t(l, "step.3"), t(l, "step.4")]
    } else {
        [t(l, "step.full.0"), t(l, "step.quick.1"), t(l, "step.quick.2"), t(l, "step.3"), t(l, "step.4")]
    }
}

fn prog(app: &mut App, ui: &mut Ui) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    if app.prog.kind == Kind::Uninstall {
        return big(ui, None, theme::ACCENT, &[(tr("removing.title"), true), (tr("removing.text"), false)], true);
    }
    let names = step_names(app);
    let cur = app.prog.current;
    card_frame(ui, 0.0, |ui| {
        for (i, name) in names.iter().enumerate() {
            let st = &app.prog.steps[i];
            let on = i == cur && !st.done;
            let done = st.done || i < cur;
            let w = ui.available_width();
            let (rect, _) = ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
            let c = pos2(rect.left() + 9.0, rect.center().y);
            if on {
                spinner(ui, c, 16.0, 2.0);
            } else if done {
                paint_icon(ui, Rect::from_center_size(c, vec2(18.0, 18.0)), "check_circle", 18.0, theme::SUCCESS);
            } else {
                paint_icon(ui, Rect::from_center_size(c, vec2(18.0, 18.0)), "radio_button_unchecked", 18.0, theme::TEXT_FAINT);
            }
            let col = if on || done { theme::TEXT } else { theme::TEXT_DIM };
            paint_text(ui, Rect::from_x_y_ranges(rect.left() + 26.0..=rect.right(), rect.y_range()), name, font(if on { Weight::Bold } else { Weight::Regular }, 13.0), col, Align::Min);
            let mb = st.mb();
            if on {
                if let Some((g, tot)) = mb {
                    paint_text(ui, rect, &format!("{}{}{} MB", g.round() as u64, t(lang, "of"), tot.round() as u64), font(Weight::Mono, 12.0), theme::TEXT_DIM, Align::Max);
                }
                bar(ui, mb.map(|(g, tot)| (g / tot) as f32));
            }
        }
    });
    if app.prog.perm {
        note(ui, 1, "warning", tr("perm"), None);
    } else if !app.prog.open {
        let full = app.prog.full;
        let key = match cur {
            3 => if full { "hint.build.full" } else { "hint.build.quick" },
            0..=2 if app.prog.kind == Kind::Install => "hint.before",
            _ if app.prog.kind == Kind::Install => "hint.almost",
            _ => "hint.stays",
        };
        para(ui, tr(key));
    }
    let w = ui.available_width();
    let (row, _) = ui.allocate_exact_size(vec2(w, 24.0), Sense::hover());
    let mut open = app.prog.open;
    widgets::collapser(&mut ui.new_child(UiBuilder::new().max_rect(row)), &mut open, tr("details"));
    app.prog.open = open;
    let tm = clock(app.prog.elapsed());
    let tw = widgets::text_width(ui, &tm, font(Weight::Mono, 12.0), 0.0);
    paint_text(ui, Rect::from_x_y_ranges(row.right() - tw..=row.right(), row.y_range()), &tm, font(Weight::Mono, 12.0), theme::TEXT_DIM, Align::Min);
    paint_text(ui, Rect::from_x_y_ranges(row.left()..=row.right() - tw - 6.0, row.y_range()), tr("time"), font(Weight::Regular, 12.0), theme::TEXT_DIM, Align::Max);
    if app.prog.open {
        log_box(ui, &app.prog.log);
    }
}

fn log_box(ui: &mut Ui, lines: &[String]) {
    let h = ui.available_height().max(76.0);
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    ui.painter().rect(rect, CornerRadius::same(theme::ROUNDING_MD), theme::PANEL_SUNKEN, Stroke::new(1.0_f32, theme::INSET_BORDER), StrokeKind::Inside);
    let mut child = ui.new_child(UiBuilder::new().max_rect(rect.shrink2(vec2(12.0, 8.0))));
    let start = lines.len().saturating_sub(400);
    let text = lines[start..].join("\n");
    egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(&mut child, |ui| {
        ui.set_width(ui.available_width());
        ui.add(egui::Label::new(RichText::new(text).font(font(Weight::Mono, 11.0)).color(theme::TEXT_DIM).line_height(Some(16.0))).wrap());
    });
}

fn done(app: &mut App, ui: &mut Ui) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    let title = tr(match app.kind { Kind::Install => "done.install", Kind::Repair => "done.repair", _ => "done.update" });
    let mut places = Vec::new();
    if app.want_desktop {
        places.push(tr("done.desktop"));
    }
    if app.want_start {
        places.push(tr("done.start"));
    }
    let text = if places.is_empty() { tr("done.none").to_owned() } else { tr("done.where").replace("{where}", &places.join(tr("done.and"))) };
    big(ui, Some("check_circle"), theme::SUCCESS, &[(title, true), (&text, false), (tr("done.tells"), false)], false);
}

fn fail(app: &mut App, ui: &mut Ui) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    let title = tr(match app.kind { Kind::Install => "fail.install", Kind::Repair => "fail.repair", Kind::Update => "fail.update", Kind::Uninstall => "fail.uninstall" });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.label(RichText::new(theme::icon("error")).font(theme::icon_font(32.0)).color(theme::DANGER));
        ui.label(RichText::new(title).font(font(Weight::Bold, 15.0)).color(theme::TEXT).line_height(Some(20.0)));
    });
    match app.fail.code.as_str() {
        "network" => para(ui, tr("fail.network")),
        "other" if !app.fail.text.is_empty() => para(ui, &app.fail.text.clone()),
        _ => para(ui, tr("fail.build")),
    }
    if app.fail.old_ok {
        note(ui, 2, "check_circle", tr("fail.oldok"), None);
    } else {
        note(ui, 0, "info", tr("fail.kept"), None);
    }
    let mut open = app.fail_open;
    widgets::collapser(ui, &mut open, tr("details"));
    app.fail_open = open;
    if open {
        log_box(ui, &app.prog.log);
    }
}

fn space(app: &mut App, ui: &mut Ui) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    let f = &app.fail;
    let drive = f.drive.trim_end_matches(['\\', '/']).to_owned();
    let free = format!("{:.1}\u{a0}GB", f.free_gb);
    let need = format!("{}\u{a0}GB", f.need_gb.round());
    let more = format!("{:.0}\u{a0}GB", (f.need_gb - f.free_gb).ceil().max(1.0));
    let first = app.kind == Kind::Install && !app.status.tools_ok;
    centered(ui, |ui| {
        ui.label(RichText::new(theme::icon("warning")).font(theme::icon_font(48.0)).color(theme::WARNING));
        ui.label(RichText::new(tr("space.title")).font(font(Weight::Bold, 18.0)).color(theme::TEXT).line_height(Some(24.0)));
        let a = tr("space.have").replace("{drive}", &drive);
        let mut job = rich(&[(&a, false), (&free, true), (tr(if first { "space.need.first" } else { "space.need" }), false), (&need, true), (tr(if first { "space.end.first" } else { "space.needend" }), false)], 13.0);
        job.halign = Align::Center;
        ui.scope(|ui| {
            ui.set_max_width(380.0);
            ui.add(egui::Label::new(job).wrap());
            ui.add(egui::Label::new(dim(&tr("space.free").replace("{more}", &more), 13.0)).halign(Align::Center));
        });
    });
}

fn ask(app: &mut App, ui: &mut Ui) {
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    let row = |ui: &mut Ui, icon: &str, text: &str| {
        let w = ui.available_width();
        let (r, _) = ui.allocate_exact_size(vec2(w, 18.0), Sense::hover());
        paint_icon(ui, Rect::from_min_size(r.min, vec2(18.0, 18.0)), icon, 18.0, theme::TEXT_DIM);
        paint_text(ui, Rect::from_x_y_ranges(r.left() + 26.0..=r.right(), r.y_range()), text, font(Weight::Regular, 13.0), theme::TEXT, Align::Min);
    };
    card_frame(ui, 8.0, |ui| {
        title_colored(ui, tr("ask.goes"), theme::DANGER);
        row(ui, "delete", tr("ask.app"));
        row(ui, "delete", tr("ask.tools"));
    });
    card_frame(ui, 8.0, |ui| {
        title_colored(ui, tr("ask.stays"), theme::SUCCESS);
        row(ui, "check", tr("ask.rooms"));
    });
    para(ui, tr("ask.again"));
}

fn title_colored(ui: &mut Ui, title: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), theme::HEADING_H), Sense::hover());
    let g = widgets::text_galley(ui, &title.to_uppercase(), font(Weight::Bold, theme::FS_SECTION), color, rect.width(), 1.1);
    widgets::paint_galley(ui, rect, g, Align::Min);
}

fn stop_dialog(app: &mut App, ctx: &Context) -> Option<Act> {
    use egui::{Area, Id, Order};
    let lang = app.lang;
    let tr = move |k: &str| t(lang, k);
    let screen = ctx.content_rect();
    Area::new(Id::new("scrim")).order(Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
        let (r, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
        ui.painter().rect_filled(r, 0.0, theme::SCRIM);
    });
    let mut out = None;
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        out = Some(Act::Keep);
    }
    let w = 400.0_f32.min(screen.width() - 48.0);
    Area::new(Id::new("stopdlg")).order(Order::Tooltip).fixed_pos(pos2(screen.center().x - w / 2.0, screen.center().y - 80.0)).show(ctx, |ui| {
        Frame::new().fill(theme::PANEL_BASE).stroke(Stroke::new(1.0_f32, theme::BORDER)).corner_radius(CornerRadius::same(theme::ROUNDING)).show(ui, |ui| {
            ui.set_width(w);
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let title = tr(match app.prog.kind { Kind::Install => "stop.install", Kind::Update => "stop.update", _ => "stop.repair" });
            let (r, _) = ui.allocate_exact_size(vec2(w, 52.0), Sense::hover());
            paint_text(ui, Rect::from_x_y_ranges(r.left() + 20.0..=r.right() - 20.0, r.y_range()), title, font(Weight::Bold, 15.0), theme::TEXT, Align::Min);
            ui.painter().hline(r.x_range(), r.bottom() - 0.5, Stroke::new(1.0_f32, theme::DIVIDER));
            let body = tr(if app.prog.kind == Kind::Install { "stop.body.install" } else { "stop.body.other" });
            Frame::new().inner_margin(Margin::symmetric(20, 16)).show(ui, |ui| {
                ui.set_width(w - 40.0);
                ui.add(egui::Label::new(dim(body, 13.0)).wrap());
            });
            let (r, _) = ui.allocate_exact_size(vec2(w, 61.0), Sense::hover());
            ui.painter().hline(r.x_range(), r.top() + 0.5, Stroke::new(1.0_f32, theme::DIVIDER));
            let keep = Btn::primary(tr("btn.keep")).large();
            let stop = Btn::secondary(tr("btn.stop")).large();
            let kw = keep.width(ui).max(96.0);
            let sw = stop.width(ui).max(96.0);
            let y = r.center().y - 18.0;
            let kr = Rect::from_min_size(pos2(r.right() - 20.0 - kw, y), vec2(kw, 36.0));
            let sr = Rect::from_min_size(pos2(kr.left() - 8.0 - sw, y), vec2(sw, 36.0));
            if stop.show_sized(&mut ui.new_child(UiBuilder::new().max_rect(sr)), sw).clicked() {
                out = Some(Act::Stop);
            }
            if keep.show_sized(&mut ui.new_child(UiBuilder::new().max_rect(kr)), kw).clicked() {
                out = Some(Act::Keep);
            }
        });
    });
    out
}

#[cfg(test)]
mod tests {
    /// Every icon the setup window draws exists in the client's icon table (an unknown name panics in a debug build).
    #[test]
    fn icons_exist() {
        for n in ["public", "desktop_windows", "sync", "check_circle", "radio_button_unchecked", "error", "info", "warning", "delete", "check", "content_copy", "play_arrow", "expand_more", "chevron_right"] {
            assert!(crate::theme::ICONS.iter().any(|(k, _)| *k == n), "{n}");
        }
    }
}
