//! Redis key browser, value editor, console and server views.

use std::collections::HashSet;

use egui::{Key, RichText};
use egui_material_icons::icons::*;
use openvclient_core::Result;
use openvclient_core::kv::{KeyDetail, KeyEntry, KvEdit, KvValue, ScanPage};
use uuid::Uuid;

use crate::app::AppCtx;
use crate::bg::{Job, poll};
use crate::theme::{self, ico};

#[derive(PartialEq, Clone, Copy)]
enum View {
    Keys,
    Console,
    Info,
    Clients,
    Slowlog,
}

pub struct RedisTab {
    pub conn: Uuid,
    pub db: u32,
    view: View,
    pattern: String,
    type_filter: Option<&'static str>,
    keys: Vec<KeyEntry>,
    /// Show keys as a `:`-delimited tree instead of a flat list.
    tree_view: bool,
    /// Colon prefixes whose children are currently visible in the tree.
    expanded: HashSet<String>,
    /// Whether the current scan result has seeded its root nodes.
    tree_init: bool,
    cursor: u64,
    scanned_once: bool,
    scan: Option<Job<Result<ScanPage>>>,
    selected: Option<String>,
    detail: Option<Result<KeyDetail>>,
    detail_job: Option<Job<Result<KeyDetail>>>,
    action: Option<Job<Result<String>>>,
    edit_text: String,
    field: String,
    value: String,
    ttl_input: String,
    rename_to: String,
    new_key: Option<(String, &'static str, String, String, String)>,
    console_input: String,
    console_log: Vec<(String, std::result::Result<String, String>)>,
    console_job: Option<Job<Result<String>>>,
    history_pos: Option<usize>,
    info: Option<Result<Vec<(String, String, String)>>>,
    info_job: Option<Job<Result<Vec<(String, String, String)>>>>,
    clients: Option<Result<Vec<Vec<(String, String)>>>>,
    clients_job: Option<Job<Result<Vec<Vec<(String, String)>>>>>,
    slow: Option<Result<Vec<(i64, i64, u64, String)>>>,
    slow_job: Option<Job<Result<Vec<(i64, i64, u64, String)>>>>,
    key_filter: String,
}

impl RedisTab {
    pub fn new(conn: Uuid, db: u32) -> Self {
        Self {
            conn,
            db,
            view: View::Keys,
            pattern: "*".into(),
            type_filter: None,
            keys: Vec::new(),
            tree_view: true,
            expanded: HashSet::new(),
            tree_init: false,
            cursor: 0,
            scanned_once: false,
            scan: None,
            selected: None,
            detail: None,
            detail_job: None,
            action: None,
            edit_text: String::new(),
            field: String::new(),
            value: String::new(),
            ttl_input: String::new(),
            rename_to: String::new(),
            new_key: None,
            console_input: String::new(),
            console_log: Vec::new(),
            console_job: None,
            history_pos: None,
            info: None,
            info_job: None,
            clients: None,
            clients_job: None,
            slow: None,
            slow_job: None,
            key_filter: String::new(),
        }
    }

    fn scan(&mut self, cx: &AppCtx, reset: bool) {
        let Some(s) = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned() else { return };
        if reset {
            self.keys.clear();
            self.cursor = 0;
            self.tree_init = false;
        }
        let (db, cur, pat, tf) = (self.db, self.cursor, self.pattern.clone(), self.type_filter);
        self.scan = Some(cx.bg.spawn("SCAN", async move { s.scan(db, cur, &pat, 1000, tf).await }));
        self.scanned_once = true;
    }

    fn load_detail(&mut self, cx: &AppCtx, key: &str) {
        let Some(s) = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned() else { return };
        let (db, k) = (self.db, key.to_string());
        self.detail_job = Some(cx.bg.spawn("", async move { s.key_detail(db, &k, 1000).await }));
    }

    fn act<F>(&mut self, cx: &AppCtx, label: &str, f: impl FnOnce(std::sync::Arc<dyn openvclient_core::kv::KeyValueSession>) -> F)
    where
        F: std::future::Future<Output = Result<String>> + Send + 'static,
    {
        let Some(s) = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned() else { return };
        self.action = Some(cx.bg.spawn(label.to_string(), f(s)));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cx: &mut AppCtx, tab_id: u64) {
        let t = theme::tokens(ui);
        if cx.conns.session(self.conn).and_then(|h| h.kv()).is_none() {
            crate::views::unsupported(ui, "Not connected");
            return;
        }
        if let Some(r) = poll(&mut self.scan) {
            match r {
                Ok(p) => {
                    self.cursor = p.cursor;
                    self.keys.extend(p.keys);
                    self.keys.sort_by(|a, b| a.key.cmp(&b.key));
                    self.keys.dedup_by(|a, b| a.key == b.key);
                }
                Err(e) => cx.toasts.error("SCAN failed", &e),
            }
        }
        if let Some(r) = poll(&mut self.detail_job) {
            if let Ok(d) = &r {
                if let KvValue::String(b) = &d.value {
                    self.edit_text = String::from_utf8_lossy(b).into_owned();
                }
                self.ttl_input = d.ttl.map(|t| t.to_string()).unwrap_or_default();
                self.rename_to = d.key.clone();
            }
            self.detail = Some(r);
        }
        if let Some(r) = poll(&mut self.action) {
            match r {
                Ok(m) => {
                    cx.toasts.ok(if m.is_empty() { "Done".to_string() } else { m });
                    if let Some(k) = self.selected.clone() {
                        self.load_detail(cx, &k);
                    }
                }
                Err(e) => cx.toasts.error("Redis command failed", &e),
            }
        }
        if let Some(r) = poll(&mut self.console_job)
            && let Some(last) = self.console_log.last_mut()
        {
            last.1 = r.map_err(|e| e.to_string());
        }
        if !self.scanned_once && self.view == View::Keys {
            self.scan(cx, true);
        }

        ui.horizontal(|ui| {
            crate::views::header(ui, ICON_KEY, &cx.profile_name(self.conn), "");
            egui::ComboBox::from_id_salt(("rdb", tab_id)).selected_text(format!("db{}", self.db)).width(70.0).show_ui(ui, |ui| {
                for i in 0..16 {
                    if ui.selectable_value(&mut self.db, i, format!("db{i}")).clicked() {
                        self.selected = None;
                        self.detail = None;
                        self.expanded.clear();
                        self.tree_init = false;
                        self.scan(cx, true);
                    }
                }
            });
            ui.separator();
            for (v, icon, label) in [
                (View::Keys, ICON_KEY, "Keys"),
                (View::Console, ICON_TERMINAL, "Console"),
                (View::Info, ICON_INFO, "Server"),
                (View::Clients, ICON_GROUP, "Clients"),
                (View::Slowlog, ICON_TIMER, "Slow log"),
            ] {
                if ui.selectable_value(&mut self.view, v, ico(icon, label)).clicked() {
                    self.info = None;
                    self.clients = None;
                    self.slow = None;
                }
            }
        });
        ui.separator();
        match self.view {
            View::Keys => self.keys_ui(ui, cx, &t, tab_id),
            View::Console => self.console_ui(ui, cx, &t),
            View::Info => {
                if self.info.is_none() && self.info_job.is_none() {
                    let s = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned().unwrap();
                    self.info_job = Some(cx.bg.spawn("INFO", async move { s.info().await }));
                }
                if let Some(r) = poll(&mut self.info_job) {
                    self.info = Some(r);
                }
                match &self.info {
                    None => crate::views::busy(ui, "Loading INFO…"),
                    Some(Err(e)) => crate::views::error_box(ui, e),
                    Some(Ok(rows)) => {
                        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                            let mut section = String::new();
                            for (s, k, v) in rows {
                                if *s != section {
                                    section = s.clone();
                                    ui.add_space(theme::space::SM);
                                    ui.label(RichText::new(section.to_uppercase()).small().strong().color(t.muted_fg));
                                }
                                ui.horizontal(|ui| {
                                    ui.add_sized([260.0, 18.0], egui::Label::new(RichText::new(k).monospace().color(t.muted_fg)).truncate());
                                    ui.label(RichText::new(v).monospace());
                                });
                            }
                        });
                    }
                }
            }
            View::Clients => {
                if self.clients.is_none() && self.clients_job.is_none() {
                    let s = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned().unwrap();
                    self.clients_job = Some(cx.bg.spawn("CLIENT LIST", async move { s.clients().await }));
                }
                if let Some(r) = poll(&mut self.clients_job) {
                    self.clients = Some(r);
                }
                if ui.button(ico(ICON_REFRESH, "Refresh")).clicked() {
                    self.clients = None;
                }
                match &self.clients {
                    None => crate::views::busy(ui, "Loading clients…"),
                    Some(Err(e)) => crate::views::error_box(ui, e),
                    Some(Ok(list)) => {
                        let list = list.clone();
                        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                            egui::Grid::new("clients").striped(true).num_columns(7).show(ui, |ui| {
                                for h in ["id", "addr", "name", "db", "age", "idle", "cmd"] {
                                    ui.label(RichText::new(h).strong());
                                }
                                ui.label("");
                                ui.end_row();
                                for c in list {
                                    let g = |k: &str| c.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone()).unwrap_or_default();
                                    for k in ["id", "addr", "name", "db", "age", "idle", "cmd"] {
                                        ui.label(RichText::new(g(k)).monospace());
                                    }
                                    let id = g("id");
                                    if ui.small_button(RichText::new("Kill…").color(t.destructive)).clicked() {
                                        let s = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned().unwrap();
                                        cx.confirm(Some(self.conn), format!("Kill client {id}?"), "The client connection is closed by the server.", "Kill", None, move |cx| {
                                            crate::views::dialogs::track(cx, format!("CLIENT KILL {id}"), "Client killed", None, async move { s.kill_client(&id).await });
                                        });
                                    }
                                    ui.end_row();
                                }
                            });
                        });
                    }
                }
            }
            View::Slowlog => {
                if self.slow.is_none() && self.slow_job.is_none() {
                    let s = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned().unwrap();
                    self.slow_job = Some(cx.bg.spawn("SLOWLOG", async move { s.slowlog(128).await }));
                }
                if let Some(r) = poll(&mut self.slow_job) {
                    self.slow = Some(r);
                }
                match &self.slow {
                    None => crate::views::busy(ui, "Loading slow log…"),
                    Some(Err(e)) => crate::views::error_box(ui, e),
                    Some(Ok(v)) if v.is_empty() => crate::views::unsupported(ui, "No slow commands recorded (see slowlog-log-slower-than)."),
                    Some(Ok(v)) => {
                        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                            egui::Grid::new("slow").striped(true).num_columns(4).show(ui, |ui| {
                                for h in ["id", "when", "duration", "command"] {
                                    ui.label(RichText::new(h).strong());
                                }
                                ui.end_row();
                                for (id, ts, us, cmd) in v {
                                    ui.label(id.to_string());
                                    ui.label(chrono::DateTime::from_timestamp(*ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default());
                                    ui.label(format!("{:.2} ms", *us as f64 / 1000.0));
                                    ui.label(RichText::new(cmd).monospace());
                                    ui.end_row();
                                }
                            });
                        });
                    }
                }
            }
        }
    }

    fn keys_ui(&mut self, ui: &mut egui::Ui, cx: &mut AppCtx, t: &theme::Tokens, tab_id: u64) {
        let avail = ui.available_width();
        egui::Panel::left(egui::Id::unique(("rkeys", tab_id))).resizable(true).default_size(avail * 0.4).show(ui, |ui| {
            let f = self.key_filter.to_lowercase();
            let keys: Vec<KeyEntry> = self.keys.iter().filter(|k| f.is_empty() || k.key.to_lowercase().contains(&f)).cloned().collect();
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.pattern).hint_text("MATCH pattern, e.g. user:*").font(egui::TextStyle::Monospace).desired_width(ui.available_width() - 120.0));
                if (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))) | ui.button(ico(ICON_SEARCH, "Scan")).clicked() {
                    self.scan(cx, true);
                }
            });
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt(("rtype", tab_id)).selected_text(self.type_filter.unwrap_or("any type")).show_ui(ui, |ui| {
                    for tf in [None, Some("string"), Some("hash"), Some("list"), Some("set"), Some("zset"), Some("stream")] {
                        if ui.selectable_value(&mut self.type_filter, tf, tf.unwrap_or("any type")).clicked() {
                            self.scan(cx, true);
                        }
                    }
                });
                ui.add(egui::TextEdit::singleline(&mut self.key_filter).hint_text("filter loaded").desired_width(110.0));
                if ui.button(String::from(ICON_ADD)).on_hover_text("New key").clicked() {
                    self.new_key = Some((String::new(), "string", String::new(), String::new(), String::new()));
                }
                let (view_icon, view_tip) = if self.tree_view { (ICON_VIEW_LIST, "Flat list: show keys in one list") } else { (ICON_ACCOUNT_TREE, "Tree: split keys on ':'") };
                if ui.button(String::from(view_icon)).on_hover_text(view_tip).clicked() {
                    self.tree_view = !self.tree_view;
                }
                if self.tree_view {
                    if ui.button(String::from(ICON_EXPAND_ALL)).on_hover_text("Expand all branches").clicked() {
                        let roots = build_key_tree(&keys);
                        let mut all = HashSet::new();
                        collect_branch_prefixes(&roots, &mut all);
                        self.expanded = all;
                    }
                    if ui.button(String::from(ICON_EXPAND_LESS)).on_hover_text("Collapse all branches").clicked() {
                        self.expanded.clear();
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{} keys loaded", self.keys.len())).small().color(t.muted_fg));
                if self.scan.is_some() {
                    ui.add(egui::Spinner::new().size(12.0));
                } else if self.cursor != 0 && ui.small_button("Load more").on_hover_text("Continue SCAN from the last cursor").clicked() {
                    self.scan(cx, false);
                } else if self.cursor == 0 && self.scanned_once {
                    ui.label(RichText::new("· scan complete").small().color(t.muted_fg));
                }
            });
            ui.separator();
            let mut clicked = None;
            // A clear empty state with a way forward, instead of a blank list.
            if keys.is_empty() && self.scan.is_none() && self.scanned_once {
                ui.add_space(theme::space::LG);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(String::from(ICON_KEY_OFF)).size(28.0).color(t.muted_fg));
                    let msg = if !self.key_filter.is_empty() {
                        "No loaded key matches the filter"
                    } else if self.pattern.trim() != "*" && !self.pattern.trim().is_empty() {
                        "No key matches this pattern"
                    } else {
                        "This database has no keys"
                    };
                    ui.label(RichText::new(msg).strong());
                    ui.label(RichText::new("Try a pattern such as user:*, session:* or *:cache").small().color(t.muted_fg));
                    ui.add_space(theme::space::SM);
                    if ui.button(ico(ICON_ADD, "Add a key")).clicked() {
                        self.new_key = Some((String::new(), "string", String::new(), String::new(), String::new()));
                    }
                });
            }
            let mut toggled = None;
            if self.tree_view {
                let roots = build_key_tree(&keys);
                if !self.tree_init {
                    // Open the top level so the structure is visible immediately.
                    for n in &roots {
                        self.expanded.insert(n.prefix.clone());
                    }
                    self.tree_init = true;
                }
                // While filtering, open every branch so no match stays hidden.
                let force_open = !f.is_empty();
                let mut rows = Vec::new();
                flatten_key_tree(&roots, 0, &self.expanded, force_open, &mut rows, &[]);
                // Row pitch = button min height (`interact_size.y`, 20px by
                // default) + `item_spacing.y` (6px in the theme). Lower the
                // button to 16px (the font's line-height floor) and use a
                // 6px gap for a 22px pitch — `show_rows` computes the same
                // `row_h + spacing.y`, then restore both styles afterwards.
                let row_h = 16.0;
                let indent = 12.0;
                // The type glyphs sit a little further left inside their cell
                // than the folder glyph, so key rows get 2px more lead-in.
                let branch_icon_slot = 11.0;
                let key_icon_slot = branch_icon_slot + 2.0;
                let saved_spacing_y = ui.style().spacing.item_spacing.y;
                let saved_interact_y = ui.style().spacing.interact_size.y;
                // Selected rows are a solid fill (padding reads clearly), but
                // the hover row is a thin stroke where a 1px pad is invisible.
                // `expansion` grows the painted frame on each state without
                // shifting layout, so give hover/active 1px to match selected.
                let saved_hover_expansion = ui.style().visuals.widgets.hovered.expansion;
                let saved_active_expansion = ui.style().visuals.widgets.active.expansion;
                ui.style_mut().spacing.item_spacing.y = 6.0;
                ui.style_mut().spacing.interact_size.y = 15.0;
                ui.style_mut().visuals.widgets.hovered.expansion = 1.0;
                ui.style_mut().visuals.widgets.active.expansion = 1.0;
                // Hover/active frames expand 1px upward. Without headroom the
                // first row's top edge is clipped by the scroll viewport, so
                // shift the whole list down 2px via content margin (does not
                // affect show_rows' virtual row positioning).
                egui::ScrollArea::vertical().auto_shrink([false, false])
                    .content_margin(egui::Margin { top: 2, ..Default::default() })
                    .show_rows(ui, row_h, rows.len(), |ui, range| {
                    for r in &rows[range] {
                        let available = ui.available_rect_before_wrap();
                        let row_rect = egui::Rect::from_min_size(available.min, egui::vec2(available.width(), row_h));
                        ui.horizontal(|ui| {
                            // Trim the button chrome in this row only, so the
                            // chevron sits close to the icon and icons align.
                            ui.style_mut().spacing.button_padding = egui::vec2(0.0, 0.0);
                            ui.style_mut().spacing.item_spacing = egui::vec2(0.0, 0.0);
                            // Thin vertical guides carry the hierarchy without
                            // extra indentation or noisy text separators.
                            for (level, &has_next) in r.guides.iter().enumerate() {
                                if has_next {
                                    let x = row_rect.left() + 5.0 + level as f32 * indent;
                                    ui.painter().line_segment(
                                        [egui::pos2(x, row_rect.top()), egui::pos2(x, row_rect.bottom())],
                                        egui::Stroke::new(1.0, t.border),
                                    );
                                }
                            }
                            ui.add_space(r.depth as f32 * indent);

                            // Chevron without a button frame: just the glyph.
                            // The following icon is pinned to a fixed column,
                            // because an empty slot would not advance egui's
                            // cursor and leaf icons would shift one column left.
                            let chevron_x = ui.cursor().min.x;
                            if r.has_children {
                                let g = if r.expanded { ICON_EXPAND_MORE } else { ICON_CHEVRON_RIGHT };
                                let btn = egui::Button::new(String::from(g)).small().frame(false);
                                if ui.add(btn).on_hover_text(if r.expanded { "Collapse" } else { "Expand" }).clicked() && !force_open {
                                    toggled = Some((r.prefix.clone(), r.expanded));
                                }
                            }
                            let slot = if r.key.is_some() { key_icon_slot } else { branch_icon_slot };
                            align_icon_column(ui, chevron_x, slot - 1.0);

                            // Give the name button 1px of horizontal padding on
                            // each side so its hover/selected frame is not glued
                            // to the glyphs. The slot above is shortened by the
                            // same 1px to keep the icon's absolute x unchanged.
                            ui.style_mut().spacing.button_padding = egui::vec2(1.0, 0.0);

                            // Icon and name live in one widget: the only gap is a
                            // single space inside the button, not the default
                            // spacing egui puts between separate widgets.
                            let sel = r.key.as_ref().is_some_and(|k| self.selected.as_deref() == Some(k.key.as_str()));
                            let (icon, icon_color, name_color, mono) = if let Some(k) = &r.key {
                                (type_icon(&k.key_type), type_color(t, &k.key_type), t.fg, true)
                            } else {
                                let g = if r.expanded { ICON_FOLDER_OPEN } else { ICON_FOLDER };
                                (g, t.muted_fg, t.muted_fg, false)
                            };
                            let mut job = egui::text::LayoutJob::default();
                            let icon_fmt = egui::TextFormat {
                                font_id: egui::FontId::proportional(13.5),
                                color: icon_color,
                                ..Default::default()
                            };
                            job.append(&String::from(icon), 0.0, icon_fmt.clone());
                            job.append(" ", 0.0, icon_fmt);
                            let name_fmt = egui::TextFormat {
                                font_id: if mono { egui::FontId::monospace(13.0) } else { egui::FontId::proportional(13.5) },
                                color: name_color,
                                ..Default::default()
                            };
                            // Just the segment is shown; hovering reveals the
                            // type plus the complete key (also in the value pane).
                            job.append(&r.label, 0.0, name_fmt);
                            let hover = if let Some(k) = &r.key {
                                key_hover_text(&k.key_type, &k.key)
                            } else {
                                r.full_key.clone()
                            };
                            let resp = ui.add(egui::Button::selectable(sel, job).truncate()).on_hover_text(hover);
                            if resp.clicked() {
                                if let Some(k) = &r.key {
                                    clicked = Some(k.key.clone());
                                } else if r.has_children && !force_open {
                                    toggled = Some((r.prefix.clone(), r.expanded));
                                }
                            }
                            // Item spacing is zero in this row, so give the
                            // trailing count/TTL a little air explicitly.
                            ui.add_space(6.0);
                            if r.has_children {
                                ui.label(RichText::new(r.count.to_string()).small().color(t.muted_fg))
                                    .on_hover_text(format!("{} keys in this branch", r.count));
                            } else if let Some(ttl) = r.key.as_ref().and_then(|k| k.ttl) {
                                ui.label(RichText::new(format!("{ttl}s")).small().color(t.muted_fg)).on_hover_text("Seconds until expiry");
                            }
                        });
                    }
                });
                ui.style_mut().spacing.item_spacing.y = saved_spacing_y;
                ui.style_mut().spacing.interact_size.y = saved_interact_y;
                ui.style_mut().visuals.widgets.hovered.expansion = saved_hover_expansion;
                ui.style_mut().visuals.widgets.active.expansion = saved_active_expansion;
                if let Some((prefix, was_open)) = toggled {
                    if was_open {
                        self.expanded.remove(&prefix);
                    } else {
                        self.expanded.insert(prefix);
                    }
                }
            } else {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, 22.0, keys.len(), |ui, range| {
                    for k in &keys[range] {
                        ui.horizontal(|ui| {
                            // Fixed badge column so key names line up.
                            ui.allocate_ui_with_layout(egui::vec2(58.0, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                theme::badge(ui, &k.key_type, type_color(t, &k.key_type));
                            });
                            let sel = self.selected.as_deref() == Some(k.key.as_str());
                            if ui.add(egui::Button::selectable(sel, RichText::new(&k.key).monospace()).truncate()).clicked() {
                                clicked = Some(k.key.clone());
                            }
                            if let Some(ttl) = k.ttl {
                                ui.label(RichText::new(format!("{ttl}s")).small().color(t.muted_fg)).on_hover_text("Seconds until expiry");
                            }
                        });
                    }
                });
            }
            if let Some(k) = clicked {
                self.selected = Some(k.clone());
                self.detail = None;
                self.load_detail(cx, &k);
            }
        });
        egui::CentralPanel::no_frame().show(ui, |ui| {
            ui.add_space(theme::space::XS);
            if let Some(nk) = &mut self.new_key {
                let mut create = false;
                let mut cancel = false;
                egui::Frame::new().fill(t.card).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(8).inner_margin(12).show(ui, |ui| {
                    ui.label(RichText::new("New key").strong());
                    egui::Grid::new("nk").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                        ui.label("Key");
                        ui.add(egui::TextEdit::singleline(&mut nk.0).font(egui::TextStyle::Monospace));
                        ui.end_row();
                        ui.label("Type");
                        egui::ComboBox::from_id_salt("nktype").selected_text(nk.1).show_ui(ui, |ui| {
                            for ty in ["string", "hash", "list", "set", "zset", "stream"] {
                                ui.selectable_value(&mut nk.1, ty, ty);
                            }
                        });
                        ui.end_row();
                        let (a, b) = match nk.1 {
                            "hash" => ("Field", Some("Value")),
                            "zset" => ("Member", Some("Score")),
                            "stream" => ("Field", Some("Value")),
                            _ => ("Value", None),
                        };
                        ui.label(a);
                        ui.add(egui::TextEdit::singleline(&mut nk.2));
                        ui.end_row();
                        if let Some(b) = b {
                            ui.label(b);
                            ui.add(egui::TextEdit::singleline(&mut nk.3));
                            ui.end_row();
                        }
                        ui.label("TTL (s)");
                        ui.add(egui::TextEdit::singleline(&mut nk.4).hint_text("none"));
                        ui.end_row();
                    });
                    ui.horizontal(|ui| {
                        create = theme::primary_button(ui, "Create").clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
                if create {
                    let (k, ty, a, b, ttl) = nk.clone();
                    let first = if b.is_empty() { vec![a] } else { vec![a, b] };
                    let ttl = ttl.trim().parse::<i64>().ok();
                    let db = self.db;
                    self.act(cx, "Create key", move |s| async move { s.create_key(db, &k, ty, first, ttl).await.map(|_| format!("Created {k}")) });
                    self.new_key = None;
                    self.scanned_once = false;
                } else if cancel {
                    self.new_key = None;
                }
                return;
            }
            let Some(key) = self.selected.clone() else {
                crate::views::unsupported(ui, "Select a key to view and edit its value.");
                return;
            };
            match &self.detail {
                None => crate::views::busy(ui, "Loading value…"),
                Some(Err(e)) => crate::views::error_box(ui, &e.clone()),
                Some(Ok(d)) => {
                    let d = d.clone();
                    self.detail_ui(ui, cx, t, &key, d);
                }
            }
        });
    }

    fn detail_ui(&mut self, ui: &mut egui::Ui, cx: &mut AppCtx, t: &theme::Tokens, key: &str, d: KeyDetail) {
        let db = self.db;
        ui.horizontal_wrapped(|ui| {
            theme::badge(ui, &d.key_type, type_color(t, &d.key_type));
            ui.label(RichText::new(key).monospace().strong());
            let mut meta = vec![format!("{} {}", d.length, if d.key_type == "string" { "bytes" } else { "elements" })];
            if let Some(m) = d.memory {
                meta.push(format!("{} in memory", openvclient_core::containers::human_bytes(m)));
            }
            if let Some(e) = &d.encoding {
                meta.push(e.clone());
            }
            ui.label(RichText::new(meta.join(" · ")).small().color(t.muted_fg));
        });
        ui.horizontal(|ui| {
            ui.label("TTL");
            ui.add(egui::TextEdit::singleline(&mut self.ttl_input).hint_text("no expiry").desired_width(80.0));
            if ui.button("Set").clicked() {
                let (k, ttl) = (key.to_string(), self.ttl_input.trim().parse::<i64>().ok());
                self.act(cx, "Set TTL", move |s| async move { s.set_ttl(db, &k, ttl).await.map(|_| "TTL updated".to_string()) });
            }
            ui.separator();
            ui.add(egui::TextEdit::singleline(&mut self.rename_to).font(egui::TextStyle::Monospace).desired_width(180.0));
            if ui.add_enabled(self.rename_to != key && !self.rename_to.is_empty(), egui::Button::new("Rename")).clicked() {
                let (from, to) = (key.to_string(), self.rename_to.clone());
                self.selected = Some(to.clone());
                self.scanned_once = false;
                self.act(cx, "Rename", move |s| async move { s.rename(db, &from, &to).await.map(|_| format!("Renamed to {to}")) });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(RichText::new(ico(ICON_DELETE, "Delete…")).color(t.destructive)).clicked() {
                    let s = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned();
                    if let Some(s) = s {
                        let k = key.to_string();
                        self.selected = None;
                        self.keys.retain(|x| x.key != k);
                        cx.confirm(Some(self.conn), format!("Delete key {k}?"), "UNLINK removes the key immediately.", "Delete", Some(k.clone()), move |cx| {
                            crate::views::dialogs::track(cx, format!("UNLINK {k}"), "Key deleted", None, async move { s.delete_keys(db, vec![k]).await.map(|_| ()) });
                        });
                    }
                }
                if ui.button(String::from(ICON_REFRESH)).on_hover_text("Reload value").clicked() {
                    self.load_detail(cx, key);
                }
            });
        });
        if d.truncated {
            ui.label(RichText::new(format!("Showing the first 1000 of {} elements.", d.length)).small().color(t.warning));
        }
        ui.separator();
        let k = key.to_string();
        let mut edit: Option<KvEdit> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match &d.value {
            KvValue::String(_) => {
                ui.add(egui::TextEdit::multiline(&mut self.edit_text).code_editor().desired_width(f32::INFINITY).desired_rows(12));
                if theme::primary_button(ui, ico(ICON_SAVE, "Save value")).on_hover_text("SET … KEEPTTL").clicked() {
                    edit = Some(KvEdit::SetString { value: self.edit_text.clone() });
                }
            }
            KvValue::Hash(items) => {
                pair_editor(ui, &mut self.field, &mut self.value, "field", "value", || ());
                if ui.button(ico(ICON_ADD, "HSET")).clicked() && !self.field.is_empty() {
                    edit = Some(KvEdit::HashSet { field: self.field.clone(), value: self.value.clone() });
                }
                egui::Grid::new("hash").striped(true).num_columns(3).show(ui, |ui| {
                    for (f, v) in items {
                        ui.label(RichText::new(f).monospace().strong());
                        ui.label(RichText::new(v).monospace());
                        ui.horizontal(|ui| {
                            if ui.small_button(String::from(ICON_EDIT)).on_hover_text("Edit").clicked() {
                                self.field = f.clone();
                                self.value = v.clone();
                            }
                            if ui.small_button(String::from(ICON_DELETE)).on_hover_text("HDEL").clicked() {
                                edit = Some(KvEdit::HashDelete { field: f.clone() });
                            }
                        });
                        ui.end_row();
                    }
                });
            }
            KvValue::List(items) => {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.value).hint_text("value"));
                    if ui.button("LPUSH").clicked() {
                        edit = Some(KvEdit::ListPush { value: self.value.clone(), head: true });
                    }
                    if ui.button("RPUSH").clicked() {
                        edit = Some(KvEdit::ListPush { value: self.value.clone(), head: false });
                    }
                });
                egui::Grid::new("list").striped(true).num_columns(3).show(ui, |ui| {
                    for (i, v) in items.iter().enumerate() {
                        ui.label(RichText::new(i.to_string()).monospace().color(t.muted_fg));
                        ui.label(RichText::new(v).monospace());
                        ui.horizontal(|ui| {
                            if ui.small_button("LSET").on_hover_text("Replace with the value above").clicked() {
                                edit = Some(KvEdit::ListSet { index: i as i64, value: self.value.clone() });
                            }
                            if ui.small_button(String::from(ICON_DELETE)).on_hover_text("LREM (first match)").clicked() {
                                edit = Some(KvEdit::ListRemove { value: v.clone() });
                            }
                        });
                        ui.end_row();
                    }
                });
            }
            KvValue::Set(items) => {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.value).hint_text("member"));
                    if ui.button("SADD").clicked() {
                        edit = Some(KvEdit::SetAdd { member: self.value.clone() });
                    }
                });
                for m in items {
                    ui.horizontal(|ui| {
                        if ui.small_button(String::from(ICON_DELETE)).on_hover_text("SREM").clicked() {
                            edit = Some(KvEdit::SetRemove { member: m.clone() });
                        }
                        ui.label(RichText::new(m).monospace());
                    });
                }
            }
            KvValue::ZSet(items) => {
                pair_editor(ui, &mut self.value, &mut self.field, "member", "score", || ());
                if ui.button("ZADD").clicked()
                    && let Ok(score) = self.field.trim().parse()
                {
                    edit = Some(KvEdit::ZAdd { member: self.value.clone(), score });
                }
                egui::Grid::new("zset").striped(true).num_columns(3).show(ui, |ui| {
                    for (m, s) in items {
                        ui.label(RichText::new(s.to_string()).monospace().color(t.muted_fg));
                        ui.label(RichText::new(m).monospace());
                        if ui.small_button(String::from(ICON_DELETE)).on_hover_text("ZREM").clicked() {
                            edit = Some(KvEdit::ZRemove { member: m.clone() });
                        }
                        ui.end_row();
                    }
                });
            }
            KvValue::Stream(entries) => {
                pair_editor(ui, &mut self.field, &mut self.value, "field", "value", || ());
                if ui.button("XADD *").clicked() && !self.field.is_empty() {
                    edit = Some(KvEdit::StreamAdd { fields: vec![(self.field.clone(), self.value.clone())] });
                }
                for (id, fields) in entries {
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button(String::from(ICON_DELETE)).on_hover_text("XDEL").clicked() {
                            edit = Some(KvEdit::StreamDelete { id: id.clone() });
                        }
                        ui.label(RichText::new(id).monospace().color(t.muted_fg));
                        for (f, v) in fields {
                            ui.label(RichText::new(format!("{f}={v}")).monospace());
                        }
                    });
                }
            }
            KvValue::Other { type_name, rendered } => {
                ui.label(RichText::new(format!("{type_name} values are shown read-only.")).color(t.muted_fg));
                ui.label(RichText::new(rendered).monospace());
            }
        });
        if let Some(e) = edit {
            self.act(cx, "Update", move |s| async move { s.edit(db, &k, e).await.map(|_| "Saved".to_string()) });
        }
    }

    fn console_ui(&mut self, ui: &mut egui::Ui, cx: &mut AppCtx, t: &theme::Tokens) {
        ui.label(RichText::new(format!("Commands run against db{}. SELECT, MONITOR and SUBSCRIBE are blocked because they would change the shared connection.", self.db)).small().color(t.muted_fg));
        let h = ui.available_height() - 40.0;
        egui::ScrollArea::vertical().max_height(h).stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            for (cmd, out) in &self.console_log {
                ui.label(RichText::new(format!("db{}> {cmd}", self.db)).monospace().color(t.info));
                match out {
                    Ok(s) => ui.label(RichText::new(s).monospace()),
                    Err(e) => ui.label(RichText::new(format!("(error) {e}")).monospace().color(t.destructive)),
                };
            }
        });
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.console_input).font(egui::TextStyle::Monospace).hint_text("e.g. HGETALL user:1").desired_width(ui.available_width() - 80.0));
            let hist: Vec<String> = self.console_log.iter().map(|(c, _)| c.clone()).collect();
            if r.has_focus() && !hist.is_empty() {
                if ui.input(|i| i.key_pressed(Key::ArrowUp)) {
                    let p = self.history_pos.map(|p| p.saturating_sub(1)).unwrap_or(hist.len() - 1);
                    self.history_pos = Some(p);
                    self.console_input = hist[p].clone();
                }
                if ui.input(|i| i.key_pressed(Key::ArrowDown))
                    && let Some(p) = self.history_pos
                {
                    let n = (p + 1).min(hist.len() - 1);
                    self.history_pos = Some(n);
                    self.console_input = hist[n].clone();
                }
            }
            let send = (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))) | ui.button("Send").clicked();
            if send && !self.console_input.trim().is_empty() && self.console_job.is_none() {
                let line = std::mem::take(&mut self.console_input);
                let db = self.db;
                if let Some(s) = cx.conns.session(self.conn).and_then(|h| h.kv()).cloned() {
                    let l2 = line.clone();
                    self.console_job = Some(cx.bg.spawn("", async move { s.command(db, &l2).await }));
                    self.console_log.push((line, Ok("…".into())));
                    self.history_pos = None;
                    self.scanned_once = false;
                }
                r.request_focus();
            }
        });
    }
}

fn pair_editor(ui: &mut egui::Ui, a: &mut String, b: &mut String, la: &str, lb: &str, _f: impl FnOnce()) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(a).hint_text(la).desired_width(180.0));
        ui.add(egui::TextEdit::singleline(b).hint_text(lb).desired_width(220.0));
    });
}

fn type_color(t: &theme::Tokens, ty: &str) -> egui::Color32 {
    match ty {
        "string" => t.info,
        "hash" => t.accent,
        "list" => t.warning,
        "set" | "zset" => t.ring,
        _ => t.muted_fg,
    }
}

/// A small icon standing in for the type badge, drawn at the same size as the
/// folder icon. Shape distinguishes the types; colour reinforces them.
fn type_icon(ty: &str) -> egui_material_icons::MaterialIcon {
    match ty {
        "string" => ICON_TEXT_FIELDS,
        "hash" => ICON_TABLE_CHART,
        "list" => ICON_VIEW_LIST,
        "set" => ICON_FORMAT_LIST_BULLETED,
        "zset" => ICON_FORMAT_LIST_NUMBERED,
        "stream" => ICON_VIEW_STREAM,
        _ => ICON_DATA_OBJECT,
    }
}

/// Hover text puts the full type name ahead of the complete key, since the
/// row itself only shows the last segment.
fn key_hover_text(ty: &str, full_key: &str) -> String {
    format!("{ty}  {full_key}")
}

/// Pin the icon to the same column on every row. egui does not advance the
/// cursor for an empty chevron slot, so leaf rows need the space added back.
fn align_icon_column(ui: &mut egui::Ui, chevron_x: f32, slot: f32) {
    let gap = chevron_x + slot - ui.cursor().min.x;
    if gap > 0.0 {
        ui.add_space(gap);
    }
}

/// A branch of the `:`-delimited key tree. `segment` is one path component;
/// `prefix` is the colon-joined path to this node and is its expansion id.
/// `key` is present when a real Redis key exists at exactly this prefix, so a
/// key that is also a parent (`user` and `user:1`) stays selectable.
#[derive(Clone, Debug)]
struct KeyTreeNode {
    segment: String,
    prefix: String,
    key: Option<KeyEntry>,
    children: Vec<KeyTreeNode>,
    /// Keys at or below this node, shown as a count on branch rows.
    count: usize,
}

/// One visible row after flattening the tree according to expansion state.
struct KeyTreeRow {
    depth: usize,
    /// Only this path segment: the ancestor rows already show the prefix, so
    /// repeating it on every leaf is what made the tree look cluttered.
    label: String,
    /// Complete Redis key, kept for tooltips and for copying the exact name.
    full_key: String,
    prefix: String,
    has_children: bool,
    expanded: bool,
    key: Option<KeyEntry>,
    count: usize,
    /// One entry per ancestor level: true when that ancestor has a later
    /// sibling, meaning a guide line should continue through this row.
    guides: Vec<bool>,
}

/// Group flat keys into a tree by splitting each key on `:`.
fn build_key_tree(keys: &[KeyEntry]) -> Vec<KeyTreeNode> {
    let mut roots: Vec<KeyTreeNode> = Vec::new();
    for k in keys {
        let segments: Vec<&str> = k.key.split(':').collect();
        let mut level = &mut roots;
        let mut prefix = String::new();
        for (i, seg) in segments.iter().enumerate() {
            if i > 0 {
                prefix.push(':');
            }
            prefix.push_str(seg);
            let idx = match level.iter().position(|n| n.segment == *seg) {
                Some(i) => i,
                None => {
                    level.push(KeyTreeNode { segment: (*seg).to_string(), prefix: prefix.clone(), key: None, children: Vec::new(), count: 0 });
                    level.len() - 1
                }
            };
            if i + 1 == segments.len() {
                level[idx].key = Some(k.clone());
            }
            level = &mut level[idx].children;
        }
    }
    finalize_key_tree(&mut roots);
    roots
}

/// Sort branches and precompute subtree counts (post-order).
fn finalize_key_tree(nodes: &mut [KeyTreeNode]) {
    for n in nodes.iter_mut() {
        finalize_key_tree(&mut n.children);
        n.count = usize::from(n.key.is_some()) + n.children.iter().map(|c| c.count).sum::<usize>();
    }
    nodes.sort_by(|a, b| a.segment.cmp(&b.segment));
}

/// Every branch prefix, used by the "expand all" toolbar action.
fn collect_branch_prefixes(nodes: &[KeyTreeNode], out: &mut HashSet<String>) {
    for n in nodes {
        if !n.children.is_empty() {
            out.insert(n.prefix.clone());
            collect_branch_prefixes(&n.children, out);
        }
    }
}

/// Expand the visible part of the tree into flat rows for `show_rows`.
/// `force_open` is used while filtering so every matching branch is visible.
/// `ancestor_guides` tracks which ancestor levels still have later siblings.
fn flatten_key_tree(
    nodes: &[KeyTreeNode],
    depth: usize,
    expanded: &HashSet<String>,
    force_open: bool,
    out: &mut Vec<KeyTreeRow>,
    ancestor_guides: &[bool],
) {
    let last = nodes.len().saturating_sub(1);
    for (i, n) in nodes.iter().enumerate() {
        let has_children = !n.children.is_empty();
        let open = force_open || expanded.contains(&n.prefix);
        // Every row shows only its own segment. The full key travels with the
        // row for the tooltip, so nothing is lost — it just stops repeating.
        // An empty segment (from `a::b`) needs a visible placeholder.
        let label = if n.segment.is_empty() { "(empty)".to_string() } else { n.segment.clone() };
        out.push(KeyTreeRow {
            depth,
            label,
            full_key: n.prefix.clone(),
            prefix: n.prefix.clone(),
            has_children,
            expanded: open,
            key: n.key.clone(),
            count: n.count,
            guides: ancestor_guides.to_vec(),
        });
        if has_children && open {
            let mut child_guides = ancestor_guides.to_vec();
            child_guides.push(i != last);
            flatten_key_tree(&n.children, depth + 1, expanded, force_open, out, &child_guides);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> KeyEntry {
        KeyEntry { key: name.into(), key_type: "string".into(), ttl: None }
    }

    fn labels(rows: &[KeyTreeRow]) -> Vec<String> {
        rows.iter().map(|r| format!("{}{}{}", "  ".repeat(r.depth), if r.has_children { "+ " } else { "- " }, r.label)).collect()
    }

    #[test]
    fn keys_are_grouped_by_colon_segments() {
        let keys = vec![key("user:1:profile"), key("user:1:settings"), key("user:2:profile"), key("session:abc")];
        let roots = build_key_tree(&keys);
        let all = roots.iter().map(|n| n.prefix.clone()).collect::<Vec<_>>();
        assert_eq!(all, vec!["session", "user"]);

        let user = &roots[1];
        assert_eq!(user.count, 3);
        assert_eq!(user.children.iter().map(|c| c.prefix.as_str()).collect::<Vec<_>>(), vec!["user:1", "user:2"]);
        assert_eq!(user.children[0].children[0].key.as_ref().unwrap().key, "user:1:profile");
    }

    #[test]
    fn a_key_that_is_also_a_prefix_stays_selectable() {
        let roots = build_key_tree(&[key("user"), key("user:1"), key("user:2")]);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].key.as_ref().unwrap().key, "user");
        assert_eq!(roots[0].count, 3);
    }

    #[test]
    fn hover_text_leads_with_the_type_then_the_full_key() {
        assert_eq!(key_hover_text("hash", "user:1:profile"), "hash  user:1:profile");
        assert_eq!(key_hover_text("string", "plain"), "string  plain");
    }

    #[test]
    fn leaves_show_only_their_segment_and_branches_are_collapsible() {
        let roots = build_key_tree(&[key("user:1:profile"), key("user:2:profile")]);
        let mut expanded = HashSet::new();
        expanded.insert("user".to_string());
        expanded.insert("user:1".to_string());

        let mut rows = Vec::new();
        flatten_key_tree(&roots, 0, &expanded, false, &mut rows, &[]);
        assert_eq!(labels(&rows), vec!["+ user", "  + 1", "    - profile", "  + 2"]);
        // The complete key is still available for the tooltip and copy.
        assert_eq!(rows[2].full_key, "user:1:profile");

        // Collapsing the root hides every descendant.
        expanded.clear();
        rows.clear();
        flatten_key_tree(&roots, 0, &expanded, false, &mut rows, &[]);
        assert_eq!(labels(&rows), vec!["+ user"]);

        // Filtering opens all branches so a match is never hidden.
        rows.clear();
        flatten_key_tree(&roots, 0, &expanded, true, &mut rows, &[]);
        assert_eq!(labels(&rows).len(), 5);
    }

    #[test]
    fn uncolonized_keys_and_empty_segments_are_preserved() {
        let roots = build_key_tree(&[key("plain"), key("a::b")]);
        let mut expanded: HashSet<String> = roots.iter().map(|n| n.prefix.clone()).collect();
        expanded.insert("a:".to_string());
        let mut rows = Vec::new();
        flatten_key_tree(&roots, 0, &expanded, false, &mut rows, &[]);
        assert_eq!(labels(&rows), vec!["+ a", "  + (empty)", "    - b", "- plain"]);
        assert_eq!(rows[2].full_key, "a::b");
    }

    #[test]
    fn guide_lines_track_ancestors_with_later_siblings() {
        let roots = build_key_tree(&[key("a:1:x"), key("a:2:x"), key("b:y")]);
        let mut expanded: HashSet<String> = roots.iter().map(|n| n.prefix.clone()).collect();
        expanded.insert("a:1".to_string());
        expanded.insert("a:2".to_string());
        let mut rows = Vec::new();
        flatten_key_tree(&roots, 0, &expanded, false, &mut rows, &[]);
        let seen: Vec<_> = rows.iter().map(|r| (r.label.as_str(), r.guides.clone())).collect();
        // "a" has a later sibling "b", so descendants keep a level-0 guide.
        assert_eq!(seen[0], ("a", vec![]));
        assert_eq!(seen[1], ("1", vec![true]));
        // "1" has a later sibling "2", so its leaf keeps both guides.
        assert_eq!(seen[2], ("x", vec![true, true]));
        assert_eq!(seen[4], ("x", vec![true, false]));
        assert_eq!(seen[6], ("y", vec![false]));
    }

    #[test]
    fn chevron_slot_keeps_leaf_icons_in_the_same_column() {
        fn icon_x(has_children: bool) -> f32 {
            let mut x = 0.0;
            egui::__run_test_ui(|ui| {
                ui.horizontal(|ui| {
                    ui.style_mut().spacing.button_padding = egui::vec2(0.0, 0.0);
                    ui.style_mut().spacing.item_spacing = egui::vec2(0.0, 0.0);
                    ui.add_space(24.0);
                    let chevron_x = ui.cursor().min.x;
                    if has_children {
                        ui.add(egui::Button::new(String::from(ICON_CHEVRON_RIGHT)).small().frame(false));
                    }
                    align_icon_column(ui, chevron_x, 11.0);
                    x = ui.cursor().min.x;
                });
            });
            x
        }
        assert_eq!(icon_x(true), icon_x(false));
    }

    #[test]
    fn expand_all_collects_every_branch() {
        let roots = build_key_tree(&[key("user:1:profile"), key("user:2:profile"), key("session:abc")]);
        let mut prefixes = HashSet::new();
        collect_branch_prefixes(&roots, &mut prefixes);
        assert_eq!(
            prefixes,
            HashSet::from(["session".to_string(), "user".to_string(), "user:1".to_string(), "user:2".to_string()])
        );
    }
}
