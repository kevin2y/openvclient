//! Connection tree: folders → connections → engine objects, loaded lazily.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use egui::{Key, RichText, Sense};
use egui_material_icons::icons::*;
use openvclient_core::kv::KvDatabase;
use openvclient_core::sql::{Catalog, FolderKind, ObjPath, ObjectKind, TreeNode};
use openvclient_core::{ConnectionProfile, Result, SessionHandle};
use uuid::Uuid;

use crate::app::{AppCtx, CatalogState, Cmd};
use crate::bg::Job;
use crate::conns::ConnState;
use crate::theme::{self, ico};
use crate::views::{dialogs::Dialog, docker::Section, kind_icon};

enum Children {
    Loading(Job<Result<Vec<TreeNode>>>),
    Ready(Vec<TreeNode>),
    Failed(String),
}

#[derive(Default)]
pub struct SidebarState {
    /// Applied filter, lowercased. Typing updates `filter_text` first and this
    /// is refreshed after a short pause so filtering never blocks keystrokes.
    pub filter: String,
    pub filter_text: String,
    filter_changed_at: Option<Instant>,
    /// Whether the drop-down result list is showing.
    pub results_open: bool,
    /// Highlighted row in the drop-down result list.
    pub results_selected: usize,
    /// Node to reveal in the tree once filtering closes: connection and the
    /// `(kind, path)` of the target object. Ancestors are expanded lazily.
    pub reveal: Option<RevealTarget>,
    children: HashMap<(Uuid, String), Children>,
    expanded: HashSet<(Uuid, String)>,
    collapsed_folders: HashSet<String>,
    kv_dbs: HashMap<Uuid, KvChildren>,
    res: HashMap<(Uuid, String), ResChildren>,
}

/// A tree node to scroll to and highlight after a filter result is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevealTarget {
    pub conn: Uuid,
    pub kind: ObjectKind,
    /// Name used to recognise the target row once it is rendered.
    name: String,
    /// Database the target lives in (from the profile's default database),
    /// used to avoid expanding unrelated database branches.
    database: Option<String>,
    scrolled: bool,
}

impl RevealTarget {
    /// Whether tree node `n` (of an already connection-matched tree) is the target.
    fn matches(&self, n: &TreeNode) -> bool {
        if n.kind != self.kind {
            return false;
        }
        if self.kind == ObjectKind::Database {
            return n.label.eq_ignore_ascii_case(&self.name);
        }
        // Tables/views/functions: SQL Server labels are "schema.name".
        n.path.name.as_deref().is_some_and(|nm| nm.eq_ignore_ascii_case(&self.name)) || n.label.rsplit('.').next().is_some_and(|tail| tail.eq_ignore_ascii_case(&self.name))
    }

    /// Whether `n` is a container on the way to the target and should be
    /// force-expanded. Only structure folders and the matching database are
    /// opened, never leaf objects, so this never expands the whole tree.
    fn is_ancestor(&self, n: &TreeNode) -> bool {
        if !n.expandable {
            return false;
        }
        match n.kind {
            ObjectKind::Folder(FolderKind::Databases | FolderKind::SystemDatabases) => true,
            ObjectKind::Database => self.database.as_deref().is_none_or(|d| n.label.eq_ignore_ascii_case(d)) || self.kind == ObjectKind::Database && n.label.eq_ignore_ascii_case(&self.name),
            ObjectKind::Schema => self.kind != ObjectKind::Database,
            ObjectKind::Folder(FolderKind::Tables | FolderKind::Views | FolderKind::MaterializedViews | FolderKind::Functions | FolderKind::Procedures | FolderKind::Programmability) => {
                self.kind != ObjectKind::Database
            }
            _ => false,
        }
    }
}

enum ResChildren {
    Loading(Job<Result<Vec<openvclient_core::resource::Node>>>),
    Ready(Vec<openvclient_core::resource::Node>),
    Failed(String),
}

enum KvChildren {
    Loading(Job<Result<Vec<KvDatabase>>>),
    Ready(Vec<KvDatabase>),
    Failed(String),
}

const ROOT: &str = "root";

fn node_key(kind: ObjectKind, path: &ObjPath) -> String {
    format!("{kind:?}|{path:?}")
}

impl SidebarState {
    /// Commit the typed text as the active filter. Called after a pause or Enter.
    fn apply_filter(&mut self) {
        self.filter = self.filter_text.trim().to_lowercase();
        self.filter_changed_at = None;
    }

    /// Dismiss the drop-down and cancel the search entirely (Esc).
    fn close_results(&mut self) {
        self.filter.clear();
        self.filter_text.clear();
        self.filter_changed_at = None;
        self.results_open = false;
        self.results_selected = 0;
    }

    /// Choose a result: clear the filter, expand the connection's root and
    /// queue the target node for reveal / scroll in the tree.
    fn choose_result(&mut self, conn: Uuid, kind: ObjectKind, name: String, database: Option<String>) {
        self.filter.clear();
        self.filter_text.clear();
        self.filter_changed_at = None;
        self.close_results();
        self.expand(conn);
        self.reveal = Some(RevealTarget { conn, kind, name, database, scrolled: false });
    }

    pub fn refresh_resource(&mut self, id: Uuid, node: &str) {
        self.res.remove(&(id, node.to_string()));
        if node.is_empty() {
            self.res.retain(|(c, _), _| *c != id);
        }
    }

    pub fn forget(&mut self, id: Uuid) {
        self.res.retain(|(c, _), _| *c != id);
        self.children.retain(|(c, _), _| *c != id);
        self.kv_dbs.remove(&id);
    }
    pub fn expand(&mut self, id: Uuid) {
        self.expanded.insert((id, ROOT.into()));
    }
    fn is_expanded(&self, id: Uuid, key: &str) -> bool {
        self.expanded.contains(&(id, key.to_string()))
    }
    fn toggle(&mut self, id: Uuid, key: &str) {
        let k = (id, key.to_string());
        if !self.expanded.remove(&k) {
            self.expanded.insert(k);
        }
    }
    /// Names of every loaded object, for global search.
    pub fn loaded_objects(&self) -> Vec<(Uuid, TreeNode)> {
        self.children
            .iter()
            .filter_map(|((c, _), ch)| if let Children::Ready(v) = ch { Some((*c, v)) } else { None })
            .flat_map(|(c, v)| v.iter().filter(|n| !matches!(n.kind, ObjectKind::Folder(_))).map(move |n| (c, n.clone())))
            .collect()
    }
    /// Expand the connection and the given node keys (used by tests and search).
    #[cfg(test)]
    pub fn expand_path(&mut self, id: Uuid, keys: &[String]) {
        self.expand(id);
        for k in keys {
            self.expanded.insert((id, k.clone()));
        }
    }

    pub fn refresh_node(&mut self, id: Uuid, kind: ObjectKind, path: &ObjPath) {
        self.children.remove(&(id, node_key(kind, path)));
    }

    /// Whether an SQL node stays visible under `filter`, including its ancestors.
    /// Only loaded branches are searched here; unloaded object names come from
    /// the cached catalog instead, without expanding the whole tree.
    fn sql_node_visible(&self, id: Uuid, n: &TreeNode, filter: &str) -> bool {
        if filter.is_empty() || n.label.to_lowercase().contains(filter) || n.detail.as_deref().is_some_and(|d| d.to_lowercase().contains(filter)) {
            return true;
        }
        if !n.expandable {
            return false;
        }
        match self.children.get(&(id, node_key(n.kind, &n.path))) {
            Some(Children::Ready(v)) => v.iter().any(|c| self.sql_node_visible(id, c, filter)),
            Some(Children::Loading(_)) | None | Some(Children::Failed(_)) => false,
        }
    }

    /// Same as [`Self::sql_node_visible`] for resource-tree nodes.
    fn res_node_visible(&self, id: Uuid, n: &openvclient_core::resource::Node, filter: &str) -> bool {
        if filter.is_empty() || n.label.to_lowercase().contains(filter) || n.id.to_lowercase().contains(filter) || n.detail.as_deref().is_some_and(|d| d.to_lowercase().contains(filter)) {
            return true;
        }
        if !n.expandable {
            return false;
        }
        match self.res.get(&(id, n.id.clone())) {
            Some(ResChildren::Ready(v)) => v.iter().any(|c| self.res_node_visible(id, c, filter)),
            Some(ResChildren::Loading(_)) | None | Some(ResChildren::Failed(_)) => false,
        }
    }

    fn kv_db_visible(&self, d: &KvDatabase, filter: &str) -> bool {
        filter.is_empty() || format!("db{} {}", d.index, d.keys).to_lowercase().contains(filter)
    }
}

fn text_matches(text: &str, filter: &str) -> bool {
    text.to_lowercase().contains(filter)
}

/// One row in the filter drop-down. `reveal` points at the tree node to open
/// when the row is chosen; `kind`/`path` also drive the icon and colour.
#[derive(Clone)]
struct FilterHit {
    kind: ObjectKind,
    label: String,
    detail: String,
    conn: Uuid,
    conn_name: String,
    /// Object path, kept for callers that need to open the object directly.
    #[allow(dead_code)]
    path: ObjPath,
    /// Default database of the connection, used to narrow reveal expansion.
    database: Option<String>,
    score: i32,
}

/// Collect every filter match across all connections into one flat list.
/// `loading` is true while any catalog or database-root lookup is still in
/// flight, so the panel can show "Searching…" instead of a false "No matches".
fn collect_filter_hits(cx: &mut AppCtx, filter: &str) -> (Vec<FilterHit>, bool) {
    let mut hits = Vec::new();
    let mut loading = false;
    if filter.is_empty() {
        return (hits, loading);
    }
    let profiles: Vec<ConnectionProfile> = cx.store.ws.profiles.clone();
    for p in profiles {
        let id = p.id;
        let default_db = {
            let d = p.param("database");
            (!d.is_empty()).then(|| d.to_string())
        };
        let session = cx.conns.session(id).cloned();
        let Some(handle) = session else { continue };
        match handle {
            SessionHandle::Sql(_) => {
                // Database names come from the object tree (root + Databases folder).
                let (dbs, db_loading) = sql_databases(cx, id);
                loading |= db_loading;
                for n in dbs {
                    if text_matches(&n.label, filter) {
                        hits.push(FilterHit {
                            kind: ObjectKind::Database,
                            label: n.label.clone(),
                            detail: n.detail.clone().unwrap_or_else(|| ObjectKind::Database.label().into()),
                            conn: id,
                            conn_name: p.name.clone(),
                            path: ObjPath::db(&n.label),
                            database: Some(n.label.clone()),
                            score: score_hit(&n.label, filter),
                        });
                    }
                }
                // Tables / views / functions come from the cached catalog.
                let cat_loading = matches!(cx.catalogs.get(&(id, None)), None | Some(CatalogState::Loading(_)));
                loading |= cat_loading;
                if let Some(catalog) = cx.catalog(id, None) {
                    for (schema, name, kind) in &catalog.objects {
                        let matched_col = catalog.columns.get(name).and_then(|cols| cols.iter().find(|c| text_matches(c, filter)));
                        if text_matches(name, filter) || text_matches(schema, filter) || matched_col.is_some() {
                            let mut path = ObjPath::default().with_name(name);
                            if !schema.is_empty() {
                                path = path.with_schema(schema);
                            }
                            let detail = if let Some(col) = matched_col {
                                format!("{} · {}", if schema.is_empty() { kind.label() } else { schema }, col)
                            } else if schema.is_empty() {
                                kind.label().to_string()
                            } else {
                                schema.clone()
                            };
                            hits.push(FilterHit {
                                kind: *kind,
                                label: name.clone(),
                                detail,
                                conn: id,
                                conn_name: p.name.clone(),
                                path,
                                database: default_db.clone().or_else(|| if schema.is_empty() { None } else { Some(schema.clone()) }),
                                score: score_hit(name, filter),
                            });
                        }
                    }
                    for name in &catalog.functions {
                        if text_matches(name, filter) {
                            hits.push(FilterHit {
                                kind: ObjectKind::Function,
                                label: name.clone(),
                                detail: "function".into(),
                                conn: id,
                                conn_name: p.name.clone(),
                                path: ObjPath::default().with_name(name),
                                database: default_db.clone(),
                                score: score_hit(name, filter),
                            });
                        }
                    }
                }
            }
            SessionHandle::KeyValue(_) => {
                if let Some(KvChildren::Ready(dbs)) = cx.sidebar.kv_dbs.get(&id) {
                    for d in dbs.iter().filter(|d| d.keys > 0 && cx.sidebar.kv_db_visible(d, filter)) {
                        hits.push(FilterHit {
                            kind: ObjectKind::Database,
                            label: format!("db{}", d.index),
                            detail: format!("{} keys", d.keys),
                            conn: id,
                            conn_name: p.name.clone(),
                            path: ObjPath::default(),
                            database: None,
                            score: score_hit(&format!("db{}", d.index), filter),
                        });
                    }
                }
            }
            SessionHandle::Containers(_) => {
                for s in Section::ALL {
                    if text_matches(s.label(), filter) {
                        hits.push(FilterHit {
                            kind: ObjectKind::Folder(FolderKind::Databases),
                            label: s.label().into(),
                            detail: p.name.clone(),
                            conn: id,
                            conn_name: p.name.clone(),
                            path: ObjPath::default(),
                            database: None,
                            score: score_hit(s.label(), filter),
                        });
                    }
                }
            }
            SessionHandle::Resource(_) => {
                if let Some(ResChildren::Ready(nodes)) = cx.sidebar.res.get(&(id, String::new())) {
                    for n in nodes.iter().filter(|n| cx.sidebar.res_node_visible(id, n, filter)) {
                        hits.push(FilterHit {
                            kind: ObjectKind::Folder(FolderKind::Databases),
                            label: n.label.clone(),
                            detail: n.id.clone(),
                            conn: id,
                            conn_name: p.name.clone(),
                            path: ObjPath::default(),
                            database: None,
                            score: score_hit(&n.label, filter),
                        });
                    }
                }
            }
        }
        // The connection itself matches by name/summary (clicking selects it).
        if text_matches(&p.name, filter) || text_matches(&p.summary(), filter) {
            hits.push(FilterHit {
                kind: ObjectKind::Schema,
                label: p.name.clone(),
                detail: p.summary(),
                conn: id,
                conn_name: p.name.clone(),
                path: ObjPath::default(),
                database: None,
                score: score_hit(&p.name, filter),
            });
        }
    }
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase())));
    hits.truncate(50);
    (hits, loading)
}

/// Prefix matches and word starts rank above mid-string hits.
fn score_hit(label: &str, filter: &str) -> i32 {
    let l = label.to_lowercase();
    if l == filter {
        1000
    } else if l.starts_with(filter) {
        600
    } else if l.contains(filter) {
        300
    } else {
        100 // matched via detail / column / schema instead
    }
}

fn catalog_matches(catalog: &Catalog, filter: &str) -> bool {
    catalog.schemas.iter().any(|s| text_matches(s, filter))
        || catalog.objects.iter().any(|(schema, name, _)| text_matches(name, filter) || text_matches(schema, filter))
        || catalog.functions.iter().any(|f| text_matches(f, filter))
        || catalog.columns.iter().any(|(table, cols)| text_matches(table, filter) || cols.iter().any(|c| text_matches(c, filter)))
}

/// Whether a SQL connection's database names or cached catalog match `filter`.
/// Both are one lightweight lookup per connection, never a full tree expansion.
fn sql_objects_match(cx: &mut AppCtx, id: Uuid, filter: &str) -> bool {
    let (dbs, _) = sql_databases(cx, id);
    if dbs.iter().any(|n| text_matches(&n.label, filter)) {
        return true;
    }
    cx.catalog(id, None).is_some_and(|c| catalog_matches(c, filter))
}

/// A connection matches its profile, its loaded tree, or its cached catalog.
/// Catalog lookup is one lightweight job per connection, instead of expanding
/// every folder in the tree on each keystroke.
fn connection_matches(cx: &mut AppCtx, p: &ConnectionProfile, filter: &str) -> bool {
    if filter.is_empty() || text_matches(&p.name, filter) || text_matches(&p.summary(), filter) {
        return true;
    }
    let id = p.id;
    match cx.conns.session(id).cloned() {
        Some(SessionHandle::Sql(_)) => {
            let loaded = match cx.sidebar.children.get(&(id, ROOT.into())) {
                Some(Children::Ready(v)) => v.iter().any(|n| cx.sidebar.sql_node_visible(id, n, filter)),
                _ => false,
            };
            loaded || sql_objects_match(cx, id, filter)
        }
        Some(SessionHandle::Resource(_)) => match cx.sidebar.res.get(&(id, String::new())) {
            Some(ResChildren::Ready(v)) => v.iter().any(|n| cx.sidebar.res_node_visible(id, n, filter)),
            _ => false,
        },
        Some(SessionHandle::KeyValue(_)) => match cx.sidebar.kv_dbs.get(&id) {
            Some(KvChildren::Ready(dbs)) => dbs.iter().any(|d| d.keys > 0 && cx.sidebar.kv_db_visible(d, filter)),
            _ => false,
        },
        Some(SessionHandle::Containers(_)) => Section::ALL.iter().any(|s| text_matches(s.label(), filter)),
        None => false,
    }
}

pub fn ui(ui: &mut egui::Ui, cx: &mut AppCtx) {
    let t = theme::tokens(ui);
    ui.add_space(theme::space::SM);
    ui.horizontal(|ui| {
        ui.label(RichText::new("CONNECTIONS").small().strong().color(t.muted_fg));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button(String::from(ICON_CREATE_NEW_FOLDER)).on_hover_text("New folder").clicked() {
                cx.dialog = Some(Dialog::new_folder());
            }
            if ui.small_button(String::from(ICON_ADD)).on_hover_text(theme::kbd("New connection (⌘N)")).clicked() {
                cx.cmd(Cmd::EditConnection(None));
            }
        });
    });
    let response = ui.add(egui::TextEdit::singleline(&mut cx.sidebar.filter_text).hint_text(ico(ICON_FILTER_LIST, "Filter")).desired_width(f32::INFINITY));
    let filter_rect = response.rect;
    if response.changed() {
        cx.sidebar.filter_changed_at = Some(Instant::now());
        cx.sidebar.results_open = !cx.sidebar.filter_text.trim().is_empty();
        cx.sidebar.results_selected = 0;
        if cx.sidebar.filter_text.trim().is_empty() {
            cx.sidebar.apply_filter();
        }
    }
    let pause_elapsed = cx.sidebar.filter_changed_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(180));
    if pause_elapsed {
        cx.sidebar.apply_filter();
    }
    ui.add_space(theme::space::XS);

    // Floating result list anchored under the filter box. This is the ONLY
    // place the filter applies: the tree below keeps rendering unchanged, so
    // typing never hides, collapses or re-orders any tree row.
    let filter = cx.sidebar.filter.clone();
    let dropdown_open = cx.sidebar.results_open && !filter.is_empty();

    // Arrow keys / Enter / Esc navigate the drop-down, but only while it is
    // actually open. These must NOT be consumed otherwise: the sidebar is
    // drawn before the main pane every frame, and egui's consume_key removes
    // the event from the whole frame's input, so an unconditional consume
    // steals Enter/Arrows/Esc from other widgets (e.g. accepting a SQL editor
    // completion with Enter, or moving its selection with the arrow keys).
    let (down, up, enter, esc) = if dropdown_open {
        ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, Key::Enter),
                i.consume_key(egui::Modifiers::NONE, Key::Escape),
            )
        })
    } else {
        (false, false, false, false)
    };
    if dropdown_open {
        if down {
            cx.sidebar.results_selected += 1;
        }
        if up {
            cx.sidebar.results_selected = cx.sidebar.results_selected.saturating_sub(1);
        }
        if esc {
            cx.sidebar.close_results();
        }
        if down || up || esc {
            ui.ctx().request_repaint();
        }
        if let Some(hit) = filter_dropdown(ui, cx, filter_rect, &filter, enter) {
            cx.sidebar.choose_result(hit.conn, hit.kind, hit.label, hit.database);
            ui.ctx().request_repaint();
        }
    }

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        if cx.store.ws.profiles.is_empty() {
            ui.add_space(theme::space::XL);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No saved connections").color(t.muted_fg));
                ui.add_space(theme::space::SM);
                if theme::primary_button(ui, ico(ICON_ADD, "Add a connection")).clicked() {
                    cx.cmd(Cmd::EditConnection(None));
                }
            });
            return;
        }
        // The tree is deliberately rendered with an EMPTY filter: the filter
        // only drives the floating result list, never hides, collapses or
        // re-orders any tree row. Choosing a result reveals its node below.
        let filter = "";
        let folders = cx.store.all_folders();
        // Root-level connections first, then folders.
        let mut root: Vec<ConnectionProfile> = cx.store.ws.profiles.iter().filter(|p| p.folder.trim_matches('/').is_empty()).cloned().collect();
        root.sort_by_key(|p| p.name.to_lowercase());
        for p in root {
            connection_row(ui, cx, &p, 0.0, &filter);
        }
        for f in folders {
            let depth = f.matches('/').count() as f32;
            let parent_collapsed = cx.sidebar.collapsed_folders.iter().any(|c| f.starts_with(&format!("{c}/")));
            if parent_collapsed {
                continue;
            }
            let mut profiles: Vec<ConnectionProfile> = cx.store.ws.profiles.iter().filter(|p| p.folder.trim_matches('/') == f).cloned().collect();
            profiles.sort_by_key(|p| p.name.to_lowercase());
            let folder_profiles: Vec<ConnectionProfile> = cx.store.ws.profiles.iter().filter(|p| p.folder.starts_with(&f)).cloned().collect();
            let matches_filter = filter.is_empty() || text_matches(&f, &filter) || folder_profiles.iter().any(|p| connection_matches(cx, p, &filter));
            if !matches_filter {
                continue;
            }
            let collapsed = cx.sidebar.collapsed_folders.contains(&f);
            let name = f.rsplit('/').next().unwrap_or(&f).to_string();
            let resp = row(ui, depth * 14.0, Some(!collapsed), if collapsed { ICON_FOLDER } else { ICON_FOLDER_OPEN }, t.muted_fg, &name, "", false);
            if resp.clicked() {
                if collapsed {
                    cx.sidebar.collapsed_folders.remove(&f);
                } else {
                    cx.sidebar.collapsed_folders.insert(f.clone());
                }
            }
            resp.context_menu(|ui| {
                if ui.button(ico(ICON_ADD, "New connection here")).clicked() {
                    cx.cmd(Cmd::NewConnectionIn(f.clone()));
                    ui.close();
                }
                if ui.button(ico(ICON_EDIT, "Rename folder…")).clicked() {
                    let leaf = f.rsplit('/').next().unwrap_or(&f).to_string();
                    cx.dialog = Some(Dialog::RenameFolder { from: f.clone(), name: leaf });
                    ui.close();
                }
                if ui.button(ico(ICON_CREATE_NEW_FOLDER, "New subfolder")).clicked() {
                    cx.dialog = Some(Dialog::new_folder_in(&f));
                    ui.close();
                }
                let empty = !cx.store.ws.profiles.iter().any(|p| p.folder.starts_with(&f));
                if ui.add_enabled(empty, egui::Button::new(ico(ICON_DELETE, "Remove empty folder"))).on_disabled_hover_text("Move or delete its connections first").clicked() {
                    cx.store.ws.folders.retain(|x| !x.starts_with(&f));
                    cx.mark_dirty();
                    ui.close();
                }
            });
            if !collapsed {
                for p in profiles {
                    connection_row(ui, cx, &p, (depth + 1.0) * 14.0, &filter);
                }
            }
        }
    });
}

/// One tree row. `expanded` = Some(state) draws a chevron.
#[allow(clippy::too_many_arguments)]
fn row(ui: &mut egui::Ui, indent: f32, expanded: Option<bool>, icon: egui_material_icons::MaterialIcon, icon_color: egui::Color32, label: &str, detail: &str, selected: bool) -> egui::Response {
    row_with_trailing(ui, indent, expanded, icon, icon_color, None, label, detail, selected, 0.0)
}

/// `trailing` reserves space at the right edge (status dot, PROD marker).
#[allow(clippy::too_many_arguments)]
fn row_with_trailing(
    ui: &mut egui::Ui,
    indent: f32,
    expanded: Option<bool>,
    icon: egui_material_icons::MaterialIcon,
    icon_color: egui::Color32,
    driver: Option<&str>,
    label: &str,
    detail: &str,
    selected: bool,
    trailing: f32,
) -> egui::Response {
    let t = theme::tokens(ui);
    let h = 24.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if selected {
        ui.painter().rect_filled(rect, 4.0, t.selection);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, t.muted);
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(rect, 4.0, egui::Stroke::new(1.5, t.ring), egui::StrokeKind::Inside);
    }
    let mut x = rect.left() + 4.0 + indent;
    let cy = rect.center().y;
    let font = egui::FontId::proportional(13.0);
    if let Some(open) = expanded {
        let g = if open { ICON_EXPAND_MORE } else { ICON_CHEVRON_RIGHT };
        ui.painter().text(egui::pos2(x + 7.0, cy), egui::Align2::CENTER_CENTER, String::from(g), egui::FontId::proportional(theme::icon::MD), t.muted_fg);
    }
    x += 16.0;
    match driver {
        Some(d) if theme::is_cartoon() => theme::paint_connector_sticker(ui.painter(), egui::pos2(x + 8.0, cy), 19.0, d, ui.visuals().dark_mode),
        _ if theme::is_cartoon() => theme::paint_cartoon_icon(ui.painter(), egui::pos2(x + 8.0, cy), 18.0, icon, ui.visuals().dark_mode),
        _ => {
            ui.painter().text(egui::pos2(x + 8.0, cy), egui::Align2::CENTER_CENTER, String::from(icon), egui::FontId::proportional(theme::icon::SM + 1.0), icon_color);
        }
    }
    x += 22.0;
    let right = rect.right() - 6.0 - trailing;
    let max_w = right - x;
    let galley = elided(ui, label, font.clone(), t.fg, max_w);
    let lw = galley.size().x;
    ui.painter().galley(egui::pos2(x, cy - galley.size().y / 2.0), galley, t.fg);
    if !detail.is_empty() && lw + 40.0 < max_w {
        let dx = x + lw + 8.0;
        let g = elided(ui, detail, egui::FontId::proportional(12.0), t.muted_fg, right - dx);
        ui.painter().galley(egui::pos2(dx, cy - g.size().y / 2.0), g, t.muted_fg);
    }
    resp.on_hover_text(if detail.is_empty() { label.to_string() } else { format!("{label}\n{detail}") })
}

/// One line of text cut to `max_w` with a trailing "…", so clipped text is
/// always visibly shortened rather than sliced mid-glyph.
pub(crate) fn elided(ui: &egui::Ui, text: &str, font: egui::FontId, color: egui::Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping { max_width: max_w.max(0.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    ui.painter().layout_job(job)
}

/// Root-tree nodes that represent a database: `Database` on MySQL/PostgreSQL/
/// SQL Server, a top-level `Schema` on SQLite (attached databases).
fn is_database_node(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Database | ObjectKind::Schema)
}

/// Load a node's children through the sidebar's shared cache. Returns
/// `(nodes, still_loading)`. The cache key matches [`node_key`] / [`ROOT`], so
/// results are reused by the expanded tree and vice versa.
fn load_sql_nodes(cx: &mut AppCtx, id: Uuid, parent: Option<(ObjectKind, ObjPath)>) -> (Vec<TreeNode>, bool) {
    let key = parent.as_ref().map(|(k, p)| node_key(*k, p)).unwrap_or_else(|| ROOT.into());
    let ck = (id, key.clone());
    if !cx.sidebar.children.contains_key(&ck) {
        let Some(s) = cx.conns.session(id).and_then(|h| h.sql()).cloned() else {
            return (vec![], false);
        };
        let p = parent.clone();
        cx.sidebar.children.insert(ck.clone(), Children::Loading(cx.bg.spawn("", async move { s.children(p).await })));
    }
    if let Some(Children::Loading(job)) = cx.sidebar.children.get_mut(&ck) {
        if let Some(r) = job.take() {
            let v = match r {
                Ok(v) => Children::Ready(v),
                Err(e) => Children::Failed(e.message),
            };
            cx.sidebar.children.insert(ck.clone(), v);
        } else if job.is_dead() {
            cx.sidebar.children.remove(&ck);
            return (vec![], true);
        }
    }
    match cx.sidebar.children.get(&ck) {
        Some(Children::Ready(v)) => (v.clone(), false),
        Some(Children::Failed(_)) => (vec![], false),
        _ => (vec![], true),
    }
}

/// Pull database-level nodes out of a set of root nodes plus the children of a
/// "Databases" folder. MySQL/PostgreSQL put `Database` nodes at the root and
/// SQLite puts top-level `Schema` nodes there, but SQL Server nests its
/// databases one level down under a `Databases` folder.
fn collect_database_nodes(roots: &[TreeNode], nested: &[TreeNode]) -> Vec<TreeNode> {
    let mut out: Vec<TreeNode> = roots.iter().filter(|n| is_database_node(n.kind)).cloned().collect();
    out.extend(nested.iter().filter(|n| matches!(n.kind, ObjectKind::Database)).cloned());
    out
}

/// Database-level nodes of a SQL connection. The catalog only carries the
/// current database's objects (and its schema names on PostgreSQL/SQL Server),
/// so database names come from the object tree. MySQL/PostgreSQL return
/// `Database` nodes at the root, SQLite returns top-level `Schema` nodes, and
/// SQL Server returns a `Databases` folder whose children are the databases.
/// Only these two fixed levels are ever loaded (never the whole object tree),
/// and the shared cache means an already-expanded tree costs nothing extra.
/// Returns `(nodes, still_loading)`.
fn sql_databases(cx: &mut AppCtx, id: Uuid) -> (Vec<TreeNode>, bool) {
    let (roots, mut loading) = load_sql_nodes(cx, id, None);
    let mut nested = Vec::new();
    for f in roots.iter().filter(|n| n.expandable && matches!(n.kind, ObjectKind::Folder(FolderKind::Databases))) {
        let (kids, kid_loading) = load_sql_nodes(cx, id, Some((f.kind, f.path.clone())));
        loading |= kid_loading;
        nested.extend(kids);
    }
    (collect_database_nodes(&roots, &nested), loading)
}

/// Floating, standalone result list shown under the filter box. Results are
/// flat and global (all connections); choosing one reveals its tree node.
/// Keyboard navigation is handled in [`ui`]; this only renders and reports clicks.
fn filter_dropdown(ui: &mut egui::Ui, cx: &mut AppCtx, anchor: egui::Rect, filter: &str, activate: bool) -> Option<FilterHit> {
    let ctx = ui.ctx().clone();
    let mut chosen = None;
    let id = egui::Id::unique("sidebar_filter_results");
    let width = anchor.width();
    let pos = anchor.left_bottom();
    let area = egui::Area::new(id).fixed_pos(pos).order(egui::Order::Foreground).movable(false);
    area.show(&ctx, |ui| {
        ui.set_width(width);
        let t = theme::tokens(ui);
        let (hits, loading) = collect_filter_hits(cx, filter);
        if activate && let Some(h) = hits.get(cx.sidebar.results_selected) {
            chosen = Some(h.clone());
        }
        let frame = egui::Frame::new().fill(t.card).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(6.0).inner_margin(egui::Margin::symmetric(4, 4));
        frame.show(ui, |ui| {
            if hits.is_empty() {
                ui.add_space(theme::space::XS);
                ui.horizontal(|ui| {
                    ui.add_space(theme::space::SM);
                    ui.label(RichText::new(if loading { "Searching…" } else { "No matches" }).small().color(t.muted_fg));
                });
                ui.add_space(theme::space::XS);
            } else {
                if cx.sidebar.results_selected >= hits.len() {
                    cx.sidebar.results_selected = hits.len() - 1;
                }
                let selected = cx.sidebar.results_selected;
                let row_h = 30.0;
                let moved = ui.input(|i| i.key_pressed(Key::ArrowDown) || i.key_pressed(Key::ArrowUp));
                egui::ScrollArea::vertical().max_height(360.0).auto_shrink([false, true]).show_rows(ui, row_h, hits.len(), |ui, range| {
                    for i in range {
                        let h = &hits[i];
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), egui::Sense::click());
                        let is_sel = i == selected;
                        if is_sel {
                            ui.painter().rect_filled(rect, 4.0, t.selection);
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 4.0, t.muted);
                        }
                        let p = ui.painter().with_clip_rect(rect.shrink(2.0));
                        let cy = rect.center().y;
                        let color = match h.kind {
                            ObjectKind::Table | ObjectKind::Database => t.info,
                            ObjectKind::View | ObjectKind::MaterializedView => t.accent,
                            ObjectKind::Function | ObjectKind::Procedure => t.warning,
                            _ => t.muted_fg,
                        };
                        p.text(egui::pos2(rect.left() + 10.0, cy), egui::Align2::LEFT_CENTER, String::from(kind_icon(h.kind)), egui::FontId::proportional(theme::icon::SM + 1.0), color);
                        let label_galley = elided(ui, &h.label, egui::FontId::proportional(13.0), t.fg, rect.width() * 0.55);
                        p.galley(egui::pos2(rect.left() + 34.0, cy - label_galley.size().y / 2.0), label_galley, t.fg);
                        // Connection name as qualifier, then object detail.
                        let qualifier = format!("{} · {}", h.conn_name, h.detail);
                        let dx = rect.left() + 34.0 + rect.width() * 0.55 + 8.0;
                        if dx < rect.right() - 6.0 {
                            let g = elided(ui, &qualifier, egui::FontId::proportional(11.0), t.muted_fg, rect.right() - 6.0 - dx);
                            p.galley(egui::pos2(dx, cy - g.size().y / 2.0), g, t.muted_fg);
                        }
                        if is_sel && moved {
                            resp.scroll_to_me(None);
                        }
                        if resp.clicked() {
                            chosen = Some(h.clone());
                        }
                        resp.on_hover_text(format!("{}\n{}\n{}", h.label, h.detail, h.conn_name));
                    }
                });
            }
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::space::SM);
            ui.label(RichText::new("↑↓ move · Enter reveal · Esc close").small().color(t.muted_fg));
        });
    });
    chosen
}

/// Flat catalog results shown while filtering, so the user sees the matched
/// table immediately without expanding the whole tree.
fn catalog_result_rows(ui: &mut egui::Ui, cx: &mut AppCtx, id: Uuid, indent: f32, filter: &str) {
    let t = theme::tokens(ui);
    let mut loading = matches!(cx.catalogs.get(&(id, None)), None | Some(CatalogState::Loading(_)));
    let mut hits: Vec<(ObjectKind, String, String, ObjPath)> = cx
        .catalog(id, None)
        .map(|catalog| {
            let mut rows = Vec::new();
            for (schema, name, kind) in &catalog.objects {
                let matched_col = catalog.columns.get(name).and_then(|cols| cols.iter().find(|c| text_matches(c, filter)));
                if text_matches(name, filter) || text_matches(schema, filter) || matched_col.is_some() {
                    let mut path = ObjPath::default().with_name(name);
                    if !schema.is_empty() {
                        path = path.with_schema(schema);
                    }
                    let detail = if let Some(col) = matched_col {
                        format!("{} · {}", if schema.is_empty() { kind.label() } else { schema }, col)
                    } else if schema.is_empty() {
                        kind.label().to_string()
                    } else {
                        schema.clone()
                    };
                    rows.push((*kind, name.clone(), detail, path));
                }
            }
            for name in &catalog.functions {
                if text_matches(name, filter) {
                    rows.push((ObjectKind::Function, name.clone(), "function".into(), ObjPath::default().with_name(name)));
                }
            }
            rows
        })
        .unwrap_or_default();
    // Database names are authoritative in the object tree's root, not in the
    // catalog (whose `schemas` are only schema names on SQL Server/PostgreSQL).
    let (dbs, db_loading) = sql_databases(cx, id);
    loading |= db_loading;
    for n in dbs {
        if text_matches(&n.label, filter) {
            hits.push((ObjectKind::Database, n.label.clone(), ObjectKind::Database.label().into(), ObjPath::db(&n.label)));
        }
    }
    hits.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    hits.truncate(50);
    if hits.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(indent + 38.0);
            ui.label(RichText::new(if loading { "Searching…" } else { "No matches" }).small().color(t.muted_fg));
        });
        return;
    }
    for (kind, name, detail, path) in hits.drain(..) {
        let color = match kind {
            ObjectKind::Table | ObjectKind::Database => t.info,
            ObjectKind::View | ObjectKind::MaterializedView => t.accent,
            ObjectKind::Function | ObjectKind::Procedure => t.warning,
            _ => t.muted_fg,
        };
        let resp = row(ui, indent, None, kind_icon(kind), color, &name, &detail, false);
        if resp.double_clicked() {
            if kind == ObjectKind::Database {
                // Match the tree's database node: open a SQL editor on that database.
                cx.cmd(Cmd::NewSql { conn: id, database: path.database.clone(), text: String::new() });
            } else if kind.has_rows() {
                cx.cmd(Cmd::OpenTable { conn: id, kind, path });
            } else {
                cx.cmd(Cmd::OpenObject { conn: id, kind, path });
            }
        }
    }
}

fn connection_row(ui: &mut egui::Ui, cx: &mut AppCtx, p: &ConnectionProfile, indent: f32, filter: &str) {
    let t = theme::tokens(ui);
    let id = p.id;
    let has_match = connection_matches(cx, p, filter);
    if !has_match {
        return;
    }
    let state = cx.conns.state(id);
    let (status_color, status_text) = match state {
        Some(ConnState::Connected(l)) => (if l.degraded { t.warning } else { t.accent }, "connected"),
        Some(ConnState::Connecting { .. }) => (t.info, "connecting"),
        Some(ConnState::Failed(_)) => (t.destructive, "failed"),
        None => (t.muted_fg.gamma_multiply(0.6), "disconnected"),
    };
    let connected = matches!(state, Some(ConnState::Connected(_)));
    let session = cx.conns.session(id).cloned();
    let open = connected && cx.sidebar.is_expanded(id, ROOT);
    let selected = cx.selected_conn == Some(id);
    let trailing = if p.environment.is_protected() { 50.0 } else { 18.0 };
    let resp =
        row_with_trailing(ui, indent, connected.then_some(open), crate::views::driver_icon(&p.driver), theme::env_color(ui, p.environment), Some(&p.driver), &p.name, &p.summary(), selected, trailing);
    // Status dot and environment marker drawn over the row's right edge.
    let r = resp.rect;
    ui.painter().circle_filled(egui::pos2(r.right() - 10.0, r.center().y), 4.0, status_color);
    if p.environment.is_protected() {
        ui.painter().text(egui::pos2(r.right() - 20.0, r.center().y), egui::Align2::RIGHT_CENTER, "PROD", egui::FontId::proportional(10.0), t.destructive);
    }
    let resp = resp.on_hover_text(format!("{} · {}", p.environment.label(), status_text));
    if resp.clicked() {
        cx.selected_conn = Some(id);
        if connected {
            cx.sidebar.toggle(id, ROOT);
        }
    }
    if resp.double_clicked() {
        if connected {
            // Both clicks of the double-click toggled the tree, so it is back as it was.
            crate::views::open_connection(cx, p);
        } else {
            cx.cmd(Cmd::Connect(id));
        }
    }
    resp.context_menu(|ui| connection_menu(ui, cx, p));
    if let Some(ConnState::Failed(e)) = cx.conns.state(id) {
        let msg = e.message.clone();
        ui.horizontal(|ui| {
            ui.add_space(indent + 42.0);
            // Truncated to the panel width: a long message must not widen the sidebar.
            ui.add(egui::Label::new(RichText::new(&msg).small().color(t.destructive)).truncate()).on_hover_text(format!("{msg}\n\nDouble-click the connection to retry"));
        });
    }
    if let Some(ConnState::Connecting { started, .. }) = cx.conns.state(id) {
        let secs = started.elapsed().as_secs();
        ui.horizontal(|ui| {
            ui.add_space(indent + 42.0);
            ui.add(egui::Spinner::new().size(12.0));
            ui.label(RichText::new(format!("connecting… {secs}s")).small().color(t.muted_fg));
            if ui.small_button("Cancel").clicked() {
                cx.conns.cancel_connect(id);
            }
        });
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
    }
    let profile_match = !filter.is_empty() && (text_matches(&p.name, filter) || text_matches(&p.summary(), filter));
    // The profile summary embeds the default database name, so a database hit
    // can look like a profile match. Prefer flat catalog results whenever the
    // filter actually matches a catalog object (incl. database names).
    let catalog_hit = !filter.is_empty() && matches!(&session, Some(SessionHandle::Sql(_))) && sql_objects_match(cx, id, filter);
    if !filter.is_empty() && matches!(&session, Some(SessionHandle::Sql(_))) && (!profile_match || catalog_hit) {
        // Filtering shows flat catalog hits; it must not expand every folder.
        catalog_result_rows(ui, cx, id, indent + 14.0, filter);
    } else if open {
        match session {
            Some(SessionHandle::Sql(_)) => sql_children(ui, cx, id, None, indent + 14.0, filter),
            Some(SessionHandle::KeyValue(_)) => kv_children(ui, cx, id, indent + 14.0, filter),
            Some(SessionHandle::Resource(_)) => resource_children(ui, cx, id, None, indent + 14.0, filter),
            Some(SessionHandle::Containers(_)) => {
                for s in Section::ALL {
                    if !filter.is_empty() && !text_matches(s.label(), filter) {
                        continue;
                    }
                    if row(ui, indent + 14.0, None, s.icon(), t.muted_fg, s.label(), "", false).clicked() {
                        cx.cmd(Cmd::OpenDocker { conn: id, section: s });
                    }
                }
            }
            None => {}
        }
    }
}

fn connection_menu(ui: &mut egui::Ui, cx: &mut AppCtx, p: &ConnectionProfile) {
    let id = p.id;
    let fav = cx.store.is_favorite(id);
    if ui.button(ico(ICON_STAR, if fav { "Remove from favourites" } else { "Add to favourites" })).clicked() {
        cx.store.toggle_favorite(id);
        cx.mark_dirty();
        ui.close();
    }
    let session = cx.conns.session(id).cloned();
    if session.is_some() {
        if let Some(SessionHandle::Sql(s)) = &session {
            if ui.button(ico(ICON_CODE, &theme::kbd("New SQL editor  ⌘T"))).clicked() {
                cx.cmd(Cmd::NewSql { conn: id, database: None, text: String::new() });
                ui.close();
            }
            let caps = s.capabilities();
            if (caps.metrics || caps.activity) && ui.button(ico(ICON_MONITORING, "Monitor")).clicked() {
                cx.cmd(Cmd::OpenMonitor(id));
                ui.close();
            }
            if caps.users && ui.button(ico(ICON_GROUP, "Users & privileges")).clicked() {
                cx.cmd(Cmd::OpenUsers(id));
                ui.close();
            }
            if caps.create_database && ui.button(ico(ICON_ADD, "New database…")).clicked() {
                cx.dialog = Some(Dialog::create_database(id));
                ui.close();
            }
        }
        if let Some(SessionHandle::KeyValue(_)) = &session
            && ui.button(ico(ICON_KEY, "Browse keys")).clicked()
        {
            cx.cmd(Cmd::OpenRedis { conn: id, db: p.param("db").parse().unwrap_or(0) });
            ui.close();
        }
        if let Some(SessionHandle::Resource(r)) = &session {
            if r.supports_terminal() && ui.button(ico(ICON_TERMINAL, "Open terminal")).clicked() {
                cx.cmd(Cmd::OpenTerminal(id));
                ui.close();
            }
            if ui.button(ico(ICON_DNS, "Open")).clicked() {
                cx.cmd(Cmd::OpenResource { conn: id, node: None, action: None });
                ui.close();
            }
            for a in r.actions("") {
                if ui.button(a.label).clicked() {
                    cx.cmd(Cmd::OpenResource { conn: id, node: None, action: Some(a.id) });
                    ui.close();
                }
            }
        }
        if let Some(SessionHandle::Containers(_)) = &session
            && ui.button(ico(ICON_DEPLOYED_CODE, "Containers")).clicked()
        {
            cx.cmd(Cmd::OpenDocker { conn: id, section: Section::Containers });
            ui.close();
        }
        if ui.button(ico(ICON_REFRESH, "Refresh")).clicked() {
            cx.cmd(Cmd::RefreshTree(id));
            cx.cmd(Cmd::InvalidateCatalog(id));
            ui.close();
        }
        if ui.button(ico(ICON_LINK_OFF, "Disconnect")).clicked() {
            cx.cmd(Cmd::Disconnect(id));
            ui.close();
        }
    } else if ui.button(ico(ICON_LINK, "Connect")).clicked() {
        cx.cmd(Cmd::Connect(id));
        ui.close();
    }
    ui.separator();
    if ui.button(ico(ICON_EDIT, "Edit connection…")).clicked() {
        cx.cmd(Cmd::EditConnection(Some(id)));
        ui.close();
    }
    if ui.button(ico(ICON_DRIVE_FILE_MOVE, "Move to folder…")).clicked() {
        cx.dialog = Some(Dialog::MoveToFolder { conn: id, folder: p.folder.clone() });
        ui.close();
    }
    if ui.button(ico(ICON_CONTENT_COPY, "Duplicate")).clicked() {
        cx.cmd(Cmd::DuplicateConnection(id));
        ui.close();
    }
    if ui.button(ico(ICON_DELETE, "Delete…")).clicked() {
        let name = p.name.clone();
        cx.confirm(None, format!("Delete connection “{name}”?"), "The saved profile and its keychain password are removed. Databases are not touched.", "Delete", None, move |cx| {
            cx.cmd(Cmd::DeleteConnection(id));
        });
        ui.close();
    }
}

fn kv_children(ui: &mut egui::Ui, cx: &mut AppCtx, id: Uuid, indent: f32, filter: &str) {
    let t = theme::tokens(ui);
    if !cx.sidebar.kv_dbs.contains_key(&id)
        && let Some(s) = cx.conns.session(id).and_then(|h| h.kv()).cloned()
    {
        cx.sidebar.kv_dbs.insert(id, KvChildren::Loading(cx.bg.spawn("", async move { s.databases().await })));
    }
    if let Some(KvChildren::Loading(job)) = cx.sidebar.kv_dbs.get_mut(&id)
        && let Some(r) = job.take()
    {
        cx.sidebar.kv_dbs.insert(
            id,
            match r {
                Ok(v) => KvChildren::Ready(v),
                Err(e) => KvChildren::Failed(e.message),
            },
        );
    }
    match cx.sidebar.kv_dbs.get(&id) {
        Some(KvChildren::Ready(dbs)) => {
            let dbs: Vec<KvDatabase> = dbs.iter().filter(|d| d.keys > 0 && cx.sidebar.kv_db_visible(d, filter)).cloned().collect();
            let any = !dbs.is_empty();
            for d in dbs {
                if row(ui, indent, None, ICON_DATABASE, t.muted_fg, &format!("db{}", d.index), &format!("{} keys", d.keys), false).clicked() {
                    cx.cmd(Cmd::OpenRedis { conn: id, db: d.index });
                }
            }
            if !any {
                ui.horizontal(|ui| {
                    ui.add_space(indent + 38.0);
                    ui.label(RichText::new(if filter.is_empty() { "All databases are empty" } else { "No matches" }).small().color(t.muted_fg));
                });
            }
            if filter.is_empty() || "console & server info".contains(filter) {
                if row(ui, indent, None, ICON_TERMINAL, t.muted_fg, "Console & server info", "", false).clicked() {
                    cx.cmd(Cmd::OpenRedis { conn: id, db: 0 });
                }
            }
        }
        Some(KvChildren::Failed(e)) => {
            let e = e.clone();
            ui.add(egui::Label::new(RichText::new(e.clone()).small().color(t.destructive)).truncate()).on_hover_text(e.clone());
        }
        _ => {
            ui.horizontal(|ui| {
                ui.add_space(indent + 20.0);
                crate::views::busy(ui, "Loading…");
            });
        }
    }
}

fn sql_children(ui: &mut egui::Ui, cx: &mut AppCtx, id: Uuid, parent: Option<(ObjectKind, ObjPath)>, indent: f32, filter: &str) {
    let t = theme::tokens(ui);
    let reveal = cx.sidebar.reveal.clone().filter(|r| r.conn == id);
    let key = parent.as_ref().map(|(k, p)| node_key(*k, p)).unwrap_or_else(|| ROOT.into());
    let ck = (id, key.clone());
    if !cx.sidebar.children.contains_key(&ck) {
        let Some(s) = cx.conns.session(id).and_then(|h| h.sql()).cloned() else { return };
        let p = parent.clone();
        cx.sidebar.children.insert(ck.clone(), Children::Loading(cx.bg.spawn("", async move { s.children(p).await })));
    }
    if let Some(Children::Loading(job)) = cx.sidebar.children.get_mut(&ck) {
        if let Some(r) = job.take() {
            let v = match r {
                Ok(v) => Children::Ready(v),
                Err(e) => Children::Failed(e.message),
            };
            cx.sidebar.children.insert(ck.clone(), v);
        } else if job.is_dead() {
            cx.sidebar.children.remove(&ck);
            return;
        }
    }
    let nodes = match cx.sidebar.children.get(&ck) {
        Some(Children::Ready(v)) => v.clone(),
        Some(Children::Failed(e)) => {
            let e = e.clone();
            ui.horizontal(|ui| {
                ui.add_space(indent + 20.0);
                ui.add(egui::Label::new(RichText::new(e.clone()).small().color(t.destructive)).truncate()).on_hover_text(e.clone());
                if ui.small_button("Retry").clicked() {
                    cx.sidebar.children.remove(&ck);
                }
            });
            return;
        }
        _ => {
            ui.horizontal(|ui| {
                ui.add_space(indent + 20.0);
                crate::views::busy(ui, "Loading…");
            });
            return;
        }
    };
    if nodes.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(indent + 38.0);
            ui.label(RichText::new(if filter.is_empty() { "Empty" } else { "No matches" }).small().color(t.muted_fg));
        });
    }
    let had_nodes = !nodes.is_empty();
    let mut shown = 0;
    for n in nodes {
        if !cx.sidebar.sql_node_visible(id, &n, filter) {
            continue;
        }
        shown += 1;
        let nk = node_key(n.kind, &n.path);
        let is_target = reveal.as_ref().is_some_and(|r| r.matches(&n));
        // Only force-open ancestors until the target has been scrolled into
        // view; afterwards the user is free to fold folders again.
        let force = reveal.as_ref().is_some_and(|r| !r.scrolled && r.is_ancestor(&n));
        let expanded = n.expandable && (force || cx.sidebar.is_expanded(id, &nk));
        if force && !cx.sidebar.is_expanded(id, &nk) {
            cx.sidebar.expanded.insert((id, nk.clone()));
        }
        let color = match n.kind {
            ObjectKind::Table | ObjectKind::Database => t.info,
            ObjectKind::View | ObjectKind::MaterializedView => t.accent,
            ObjectKind::Function | ObjectKind::Procedure => t.warning,
            ObjectKind::Constraint | ObjectKind::Index => t.warning,
            _ => t.muted_fg,
        };
        let resp = row(ui, indent, n.expandable.then_some(expanded), kind_icon(n.kind), color, &n.label, n.detail.as_deref().unwrap_or(""), is_target);
        if is_target && reveal.as_ref().is_some_and(|r| !r.scrolled) {
            resp.scroll_to_me(Some(egui::Align::Center));
            if let Some(r) = cx.sidebar.reveal.as_mut() {
                r.scrolled = true;
            }
        }
        if resp.clicked() && n.expandable {
            cx.sidebar.toggle(id, &nk);
        }
        if resp.clicked() {
            match n.kind {
                ObjectKind::Folder(FolderKind::Security) => cx.cmd(Cmd::OpenUsers(id)),
                ObjectKind::Folder(FolderKind::ActivityMonitor) => cx.cmd(Cmd::OpenMonitor(id)),
                _ => {}
            }
        }
        if resp.double_clicked() {
            if n.kind.has_rows() {
                cx.cmd(Cmd::OpenTable { conn: id, kind: n.kind, path: n.path.clone() });
            } else if matches!(n.kind, ObjectKind::Function | ObjectKind::Procedure | ObjectKind::Trigger | ObjectKind::Sequence | ObjectKind::Event | ObjectKind::Index | ObjectKind::Constraint) {
                cx.cmd(Cmd::OpenObject { conn: id, kind: n.kind, path: n.path.clone() });
            }
        }
        let node = n.clone();
        resp.context_menu(|ui| object_menu(ui, cx, id, &node));
        if expanded {
            sql_children(ui, cx, id, Some((n.kind, n.path.clone())), indent + 14.0, filter);
        }
    }
    if !filter.is_empty() && had_nodes && shown == 0 {
        ui.horizontal(|ui| {
            ui.add_space(indent + 38.0);
            ui.label(RichText::new("No matches").small().color(t.muted_fg));
        });
    }
}

fn object_menu(ui: &mut egui::Ui, cx: &mut AppCtx, id: Uuid, n: &TreeNode) {
    let Some(s) = cx.conns.session(id).and_then(|h| h.sql()).cloned() else { return };
    let caps = s.capabilities();
    let d = s.dialect();
    let qualified = d.qualified(n.path.schema.as_deref().or(if d == openvclient_core::sqltext::Dialect::MySql { n.path.database.as_deref() } else { None }), n.path.name.as_deref().unwrap_or(""));
    // Opening a SQL editor is the primary action on a database: keep it first.
    if n.kind == ObjectKind::Database && ui.button(ico(ICON_CODE, "New SQL editor")).clicked() {
        cx.cmd(Cmd::NewSql { conn: id, database: n.path.database.clone(), text: String::new() });
        ui.close();
    }
    if n.kind.has_rows() {
        if ui.button(ico(ICON_TABLE_ROWS, "Open data")).clicked() {
            cx.cmd(Cmd::OpenTable { conn: id, kind: n.kind, path: n.path.clone() });
            ui.close();
        }
        if ui.button(ico(ICON_CODE, "Query in new editor")).clicked() {
            cx.cmd(Cmd::NewSql { conn: id, database: n.path.database.clone(), text: format!("SELECT *\nFROM {qualified}\nLIMIT 100;\n") });
            ui.close();
        }
    }
    if !matches!(n.kind, ObjectKind::Folder(_) | ObjectKind::Column) && ui.button(ico(ICON_DATA_OBJECT, "Structure & DDL")).clicked() {
        cx.cmd(Cmd::OpenObject { conn: id, kind: n.kind, path: n.path.clone() });
        ui.close();
    }
    if ui.button(ico(ICON_CONTENT_COPY, "Copy name")).clicked() {
        ui.ctx().copy_text(if n.kind.has_rows() { qualified.clone() } else { n.label.clone() });
        ui.close();
    }
    match n.kind {
        ObjectKind::Database => {
            if d == openvclient_core::sqltext::Dialect::MySql {
                if ui.button(ico(ICON_SCHEMA, "ER diagram")).clicked() {
                    cx.cmd(Cmd::OpenErd { conn: id, database: n.path.database.clone(), schema: n.label.clone() });
                    ui.close();
                }
                if ui.button(ico(ICON_COMPARE_ARROWS, "Compare with…")).clicked() {
                    cx.cmd(Cmd::OpenCompare { conn: id, database: n.path.database.clone(), schema: n.label.clone() });
                    ui.close();
                }
            }
            if caps.create_schema && ui.button(ico(ICON_ADD, "New schema…")).clicked() {
                cx.dialog = Some(Dialog::create_schema(id, n.path.database.clone()));
                ui.close();
            }
            if caps.database_offline {
                let offline = n.detail.as_deref().unwrap_or("").contains("offline");
                let (label, online) = if offline { ("Bring online", true) } else { ("Take offline…", false) };
                if ui.button(ico(ICON_POWER_SETTINGS_NEW, label)).clicked() {
                    let (s, db) = (s.clone(), n.label.clone());
                    if online {
                        crate::views::dialogs::track(cx, format!("ALTER DATABASE {db} SET ONLINE"), "Database is online", Some(id), async move { s.set_database_online(&db, true).await });
                    } else {
                        cx.confirm(
                            Some(id),
                            format!("Take {db} offline?"),
                            "Open transactions are rolled back and every session is disconnected. Nobody can use the database until it is brought online.",
                            "Take offline",
                            Some(db.clone()),
                            move |cx| {
                                crate::views::dialogs::track(cx, format!("ALTER DATABASE {db} SET OFFLINE"), "Database is offline", Some(id), async move { s.set_database_online(&db, false).await });
                            },
                        );
                    }
                    ui.close();
                }
            }
            if caps.backup && ui.button(ico(ICON_BACKUP, "Back up…")).clicked() {
                if caps.server_side_backup {
                    cx.dialog = Some(Dialog::server_backup(id, n.label.clone(), false));
                } else {
                    crate::views::dialogs::start_backup(cx, id, n.path.database.clone(), &n.label);
                }
                ui.close();
            }
            if caps.restore && ui.button(ico(ICON_RESTORE, "Restore from file…")).clicked() {
                if caps.server_side_backup {
                    cx.dialog = Some(Dialog::server_backup(id, n.label.clone(), true));
                } else {
                    crate::views::dialogs::start_restore(cx, id, n.path.database.clone(), &n.label);
                }
                ui.close();
            }
            if caps.database_connection_toggle {
                ui.menu_button(ico(ICON_POWER_SETTINGS_NEW, "Connections"), |ui| {
                    for (allow, label) in [(true, "Allow new connections"), (false, "Block new connections")] {
                        if ui.button(label).clicked() {
                            let db = n.label.clone();
                            let s = s.clone();
                            crate::views::dialogs::track(cx, format!("ALTER DATABASE {db}"), if allow { "New connections allowed" } else { "New connections blocked" }, Some(id), async move {
                                s.set_database_allow_connections(&db, allow).await
                            });
                            ui.close();
                        }
                    }
                });
            }
        }
        ObjectKind::Schema => {
            if ui.button(ico(ICON_SCHEMA, "ER diagram")).clicked() {
                cx.cmd(Cmd::OpenErd { conn: id, database: n.path.database.clone(), schema: n.label.clone() });
                ui.close();
            }
            if ui.button(ico(ICON_COMPARE_ARROWS, "Compare with…")).clicked() {
                cx.cmd(Cmd::OpenCompare { conn: id, database: n.path.database.clone(), schema: n.label.clone() });
                ui.close();
            }
            if ui.button(ico(ICON_CODE, "New SQL editor")).clicked() {
                let text = if d == openvclient_core::sqltext::Dialect::Postgres { format!("SET search_path TO {};\n\n", d.quote_ident(&n.label)) } else { String::new() };
                cx.cmd(Cmd::NewSql { conn: id, database: n.path.database.clone(), text });
                ui.close();
            }
            if caps.backup && n.path.schema.as_deref() == Some("main") && ui.button(ico(ICON_BACKUP, "Back up…")).clicked() {
                crate::views::dialogs::start_backup(cx, id, None, &n.label);
                ui.close();
            }
            if caps.restore && n.path.schema.as_deref() == Some("main") && ui.button(ico(ICON_RESTORE, "Restore from file…")).clicked() {
                crate::views::dialogs::start_restore(cx, id, None, &n.label);
                ui.close();
            }
        }
        ObjectKind::Folder(f) => {
            if let Some(tpl) = template(d, f, &n.path)
                && ui.button(ico(ICON_ADD, &format!("New {}…", f.label().trim_end_matches('s').to_lowercase()))).clicked()
            {
                cx.cmd(Cmd::NewSql { conn: id, database: n.path.database.clone(), text: tpl });
                ui.close();
            }
        }
        _ => {}
    }
    if n.expandable && ui.button(ico(ICON_REFRESH, "Refresh")).clicked() {
        cx.sidebar.refresh_node(id, n.kind, &n.path);
        ui.close();
    }
    // Destructive actions last, behind confirmation.
    let droppable = match n.kind {
        ObjectKind::Database => caps.drop_database,
        ObjectKind::Folder(_) => false,
        _ => caps.edit_data || caps.drop_database,
    };
    if n.kind == ObjectKind::Table && caps.truncate {
        ui.separator();
        if ui.button(RichText::new(ico(ICON_CLEAR_ALL, "Truncate…")).color(theme::tokens(ui).destructive)).clicked() {
            let s = s.clone();
            let path = n.path.clone();
            let label = n.label.clone();
            cx.confirm(Some(id), format!("Truncate {label}?"), "Every row is removed immediately. This cannot be undone.", "Truncate", Some(label.clone()), move |cx| {
                crate::views::dialogs::track(cx, format!("TRUNCATE {label}"), "Table truncated", Some(id), async move { s.truncate(&path).await });
            });
            ui.close();
        }
    }
    if droppable && n.kind.sql_keyword().is_some() || matches!(n.kind, ObjectKind::Column | ObjectKind::Constraint) && caps.edit_data {
        if n.kind != ObjectKind::Table {
            ui.separator();
        }
        if ui.button(RichText::new(ico(ICON_DELETE, &format!("Drop {}…", n.kind.label().to_lowercase()))).color(theme::tokens(ui).destructive)).clicked() {
            let s = s.clone();
            let kind = n.kind;
            let path = n.path.clone();
            let label = n.label.clone();
            let cascade_ok = d == openvclient_core::sqltext::Dialect::Postgres;
            let body = if cascade_ok { "Dependent objects block the drop (no CASCADE). This cannot be undone." } else { "This cannot be undone." };
            cx.confirm(Some(id), format!("Drop {} {label}?", kind.label().to_lowercase()), body, "Drop", Some(label.clone()), move |cx| {
                crate::views::dialogs::track(cx, format!("DROP {label}"), "Dropped", Some(id), async move { s.drop_object(kind, &path, false).await });
            });
            ui.close();
        }
    }
}

/// Engine-specific CREATE templates opened in a SQL editor.
fn template(d: openvclient_core::sqltext::Dialect, f: FolderKind, p: &ObjPath) -> Option<String> {
    use openvclient_core::sqltext::Dialect::*;
    let q = |name: &str| d.qualified(if d == MySql { p.database.as_deref() } else { p.schema.as_deref() }, name);
    Some(match (d, f) {
        (Postgres, FolderKind::Tables) => {
            format!("CREATE TABLE {} (\n    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n    name text NOT NULL,\n    created_at timestamptz NOT NULL DEFAULT now()\n);\n", q("new_table"))
        }
        (MySql, FolderKind::Tables) => format!(
            "CREATE TABLE {} (\n    id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,\n    name VARCHAR(255) NOT NULL,\n    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;\n",
            q("new_table")
        ),
        (Sqlite, FolderKind::Tables) => {
            format!("CREATE TABLE {} (\n    id INTEGER PRIMARY KEY,\n    name TEXT NOT NULL,\n    created_at TEXT NOT NULL DEFAULT (datetime('now'))\n) STRICT;\n", q("new_table"))
        }
        (_, FolderKind::Views) => format!("CREATE VIEW {} AS\nSELECT 1 AS example;\n", q("new_view")),
        (Postgres, FolderKind::MaterializedViews) => format!("CREATE MATERIALIZED VIEW {} AS\nSELECT 1 AS example\nWITH DATA;\n", q("new_view")),
        (Postgres, FolderKind::Functions) => {
            format!("CREATE OR REPLACE FUNCTION {}(a integer, b integer)\nRETURNS integer\nLANGUAGE sql\nIMMUTABLE\nAS $$\n    SELECT a + b\n$$;\n", q("new_function"))
        }
        (Postgres, FolderKind::Procedures) => format!("CREATE OR REPLACE PROCEDURE {}()\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    -- body\nEND;\n$$;\n", q("new_procedure")),
        (Postgres, FolderKind::Sequences) => format!("CREATE SEQUENCE {} START 1;\n", q("new_sequence")),
        (MySql, FolderKind::Procedures) => format!("DELIMITER //\nCREATE PROCEDURE {}()\nBEGIN\n    SELECT 1;\nEND //\nDELIMITER ;\n", q("new_procedure")),
        (MySql, FolderKind::Functions) => format!("DELIMITER //\nCREATE FUNCTION {}(a INT, b INT) RETURNS INT DETERMINISTIC\nBEGIN\n    RETURN a + b;\nEND //\nDELIMITER ;\n", q("new_function")),
        (MySql, FolderKind::Events) => format!("CREATE EVENT {}\nON SCHEDULE EVERY 1 DAY\nDO\n    DELETE FROM some_table WHERE created_at < NOW() - INTERVAL 30 DAY;\n", q("new_event")),
        (Sqlite, FolderKind::Triggers) => "CREATE TRIGGER new_trigger AFTER INSERT ON some_table\nBEGIN\n    SELECT 1;\nEND;\n".to_string(),
        (MySql, FolderKind::Triggers) => format!("CREATE TRIGGER {}\nBEFORE INSERT ON some_table\nFOR EACH ROW\nSET NEW.created_at = NOW();\n", q("new_trigger")),
        (_, FolderKind::Indexes) => format!("CREATE INDEX new_index ON {} (column_name);\n", q(p.name.as_deref().unwrap_or("table_name"))),
        _ => return None,
    })
}

fn resource_children(ui: &mut egui::Ui, cx: &mut AppCtx, id: Uuid, parent: Option<String>, indent: f32, filter: &str) {
    use openvclient_core::resource::Node;
    let t = theme::tokens(ui);
    let key = (id, parent.clone().unwrap_or_default());
    if !cx.sidebar.res.contains_key(&key) {
        let Some(s) = cx.conns.session(id).and_then(|h| h.resource()).cloned() else { return };
        let p = parent.clone();
        cx.sidebar.res.insert(key.clone(), ResChildren::Loading(cx.bg.spawn("", async move { s.children(p.as_deref()).await })));
    }
    if let Some(ResChildren::Loading(job)) = cx.sidebar.res.get_mut(&key)
        && let Some(r) = job.take()
    {
        let v = match r {
            Ok(v) => ResChildren::Ready(v),
            Err(e) => ResChildren::Failed(e.message),
        };
        cx.sidebar.res.insert(key.clone(), v);
    }
    let nodes: Vec<Node> = match cx.sidebar.res.get(&key) {
        Some(ResChildren::Ready(v)) => v.clone(),
        Some(ResChildren::Failed(e)) => {
            let e = e.clone();
            ui.horizontal(|ui| {
                ui.add_space(indent + 20.0);
                ui.add(egui::Label::new(RichText::new(e.clone()).small().color(t.destructive)).truncate()).on_hover_text(e.clone());
                if ui.small_button("Retry").clicked() {
                    cx.sidebar.res.remove(&key);
                }
            });
            return;
        }
        _ => {
            ui.horizontal(|ui| {
                ui.add_space(indent + 20.0);
                crate::views::busy(ui, "Loading…");
            });
            return;
        }
    };
    if nodes.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(indent + 38.0);
            ui.label(RichText::new(if filter.is_empty() { "Empty" } else { "No matches" }).small().color(t.muted_fg));
        });
    }
    let s = cx.conns.session(id).and_then(|h| h.resource()).cloned();
    // Storage: the sidebar shows folders; files are browsed in the file manager.
    let folders_only = s.as_ref().is_some_and(|s| s.file_browser());
    let had_nodes = !nodes.is_empty();
    let mut shown = 0;
    for n in nodes {
        if folders_only && !n.expandable && n.kind != "terminal" {
            continue;
        }
        if !cx.sidebar.res_node_visible(id, &n, filter) {
            continue;
        }
        shown += 1;
        let nk = format!("res|{}", n.id);
        let expanded = n.expandable && cx.sidebar.is_expanded(id, &nk);
        let resp = row(ui, indent, n.expandable.then_some(expanded), crate::views::resource::node_icon(n.icon), t.info, &n.label, n.detail.as_deref().unwrap_or(""), false);
        if resp.clicked() {
            if n.expandable {
                cx.sidebar.toggle(id, &nk);
            }
            if n.kind == "terminal" {
                cx.cmd(Cmd::OpenTerminal(id));
            } else if n.openable {
                cx.cmd(Cmd::OpenResource { conn: id, node: Some(n.clone()), action: None });
            }
        }
        if let Some(s) = &s {
            let actions = s.actions(&n.kind);
            let node = n.clone();
            resp.context_menu(|ui| {
                if node.openable && ui.button(ico(ICON_VISIBILITY, "Open")).clicked() {
                    cx.cmd(Cmd::OpenResource { conn: id, node: Some(node.clone()), action: None });
                    ui.close();
                }
                for a in &actions {
                    let label = if a.destructive { RichText::new(a.label).color(t.destructive) } else { RichText::new(a.label) };
                    if ui.button(label).clicked() {
                        cx.cmd(Cmd::OpenResource { conn: id, node: Some(node.clone()), action: Some(a.id) });
                        ui.close();
                    }
                }
                if node.expandable && ui.button(ico(ICON_REFRESH, "Refresh")).clicked() {
                    cx.sidebar.refresh_resource(id, &node.id);
                    ui.close();
                }
                if ui.button(ico(ICON_CONTENT_COPY, "Copy name")).clicked() {
                    ui.ctx().copy_text(node.label.clone());
                    ui.close();
                }
            });
        }
        if expanded {
            resource_children(ui, cx, id, Some(n.id.clone()), indent + 14.0, filter);
        }
    }
    if !filter.is_empty() && had_nodes && shown == 0 {
        ui.horizontal(|ui| {
            ui.add_space(indent + 38.0);
            ui.label(RichText::new("No matches").small().color(t.muted_fg));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openvclient_core::sql::{FolderKind, ObjPath, ObjectKind, TreeNode};

    fn leaf(kind: ObjectKind, label: &str, path: ObjPath) -> TreeNode {
        TreeNode { kind, label: label.into(), path, detail: None, expandable: false }
    }

    #[test]
    fn sql_filter_keeps_ancestors_of_matching_objects() {
        let id = Uuid::nil();
        let mut sidebar = SidebarState::default();
        let schema_path = ObjPath::default().with_schema("public");
        let tables_path = schema_path.clone().with_name("tables");
        let tables = TreeNode::folder(FolderKind::Tables, tables_path.clone());
        let orders = leaf(ObjectKind::Table, "orders", tables_path.clone().with_name("orders"));
        let users = leaf(ObjectKind::Table, "users", tables_path.clone().with_name("users"));
        sidebar.children.insert((id, node_key(ObjectKind::Folder(FolderKind::Tables), &tables_path)), Children::Ready(vec![orders.clone(), users]));
        let schema = TreeNode::new(ObjectKind::Schema, "public", schema_path.clone());
        sidebar.children.insert((id, node_key(ObjectKind::Schema, &schema_path)), Children::Ready(vec![tables.clone()]));

        let other_path = ObjPath::default().with_schema("other");
        let other = TreeNode::new(ObjectKind::Schema, "other", other_path.clone());
        sidebar.children.insert((id, node_key(ObjectKind::Schema, &other_path)), Children::Ready(vec![]));

        assert!(sidebar.sql_node_visible(id, &tables, "orders"));
        assert!(sidebar.sql_node_visible(id, &schema, "orders"));
        assert!(sidebar.sql_node_visible(id, &orders, "orders"));
        assert!(!sidebar.sql_node_visible(id, &other, "orders"));
    }

    #[test]
    fn sql_filter_does_not_keep_unloaded_branches() {
        let id = Uuid::nil();
        let sidebar = SidebarState::default();
        let path = ObjPath::default().with_schema("public");
        let schema = TreeNode::new(ObjectKind::Schema, "public", path);
        assert!(!sidebar.sql_node_visible(id, &schema, "orders"));
    }

    #[test]
    fn catalog_search_matches_tables_and_columns() {
        let catalog = Catalog {
            schemas: vec!["public".into()],
            objects: vec![("public".into(), "orders".into(), ObjectKind::Table)],
            columns: HashMap::from([("orders".into(), vec!["email".into()])]),
            functions: vec![],
        };
        assert!(catalog_matches(&catalog, "orders"));
        assert!(catalog_matches(&catalog, "email"));
        assert!(catalog_matches(&catalog, "public")); // database / schema name
        assert!(!catalog_matches(&catalog, "missing"));
    }

    #[test]
    fn database_nodes_cover_sqlserver_and_sqlite() {
        // SQL Server / MySQL / PostgreSQL expose databases as Database nodes.
        assert!(is_database_node(ObjectKind::Database));
        // SQLite exposes attached databases as top-level Schema nodes.
        assert!(is_database_node(ObjectKind::Schema));
        // Objects are not database-level nodes.
        assert!(!is_database_node(ObjectKind::Table));
        assert!(!is_database_node(ObjectKind::Folder(FolderKind::Tables)));
    }

    #[test]
    fn sqlserver_databases_are_found_under_folder() {
        // SQL Server's root only has folders; databases live one level down.
        let roots = vec![TreeNode::folder(FolderKind::Databases, ObjPath::default()), TreeNode::folder(FolderKind::Security, ObjPath::default())];
        let nested = vec![
            TreeNode::new(ObjectKind::Database, "LC1023", ObjPath::db("LC1023")),
            TreeNode::new(ObjectKind::Database, "LCM3v81_ERP", ObjPath::db("LCM3v81_ERP")),
            TreeNode::folder(FolderKind::SystemDatabases, ObjPath::default()),
        ];
        let dbs = collect_database_nodes(&roots, &nested);
        let names: Vec<&str> = dbs.iter().map(|n| n.label.as_str()).collect();
        assert!(names.contains(&"LC1023"));
        assert!(names.contains(&"LCM3v81_ERP"));
        assert_eq!(names.len(), 2, "folders must not be mistaken for databases");
        // Filtering by prefix must match both names, as in the reported case.
        assert!(dbs.iter().any(|n| n.label.to_lowercase().contains("lc")));
    }

    #[test]
    fn reveal_matches_database_and_schema_qualified_table() {
        let id = Uuid::nil();
        let db_target = RevealTarget { conn: id, kind: ObjectKind::Database, name: "LC1023".into(), database: Some("LC1023".into()), scrolled: false };
        assert!(db_target.matches(&TreeNode::new(ObjectKind::Database, "LC1023", ObjPath::db("LC1023"))));
        assert!(!db_target.matches(&TreeNode::new(ObjectKind::Database, "other", ObjPath::db("other"))));

        // SQL Server table labels are "schema.name"; a plain name must still match.
        let tbl_target = RevealTarget { conn: id, kind: ObjectKind::Table, name: "orders".into(), database: Some("LC1023".into()), scrolled: false };
        let qualified = TreeNode::new(ObjectKind::Table, "dbo.orders", ObjPath::db("LC1023").with_schema("dbo").with_name("orders"));
        assert!(tbl_target.matches(&qualified));
        assert!(tbl_target.matches(&leaf(ObjectKind::Table, "orders", ObjPath::default().with_name("orders"))));
        assert!(!tbl_target.matches(&leaf(ObjectKind::View, "orders", ObjPath::default().with_name("orders"))));
    }

    #[test]
    fn reveal_ancestors_only_expand_structure() {
        let id = Uuid::nil();
        let target = RevealTarget { conn: id, kind: ObjectKind::Table, name: "orders".into(), database: Some("LC1023".into()), scrolled: false };
        // Structure on the way to the object is expanded.
        assert!(target.is_ancestor(&TreeNode::folder(FolderKind::Databases, ObjPath::default())));
        assert!(target.is_ancestor(&TreeNode::new(ObjectKind::Database, "LC1023", ObjPath::db("LC1023"))));
        assert!(target.is_ancestor(&TreeNode::folder(FolderKind::Tables, ObjPath::db("LC1023"))));
        // Unrelated databases and leaf objects are left alone.
        assert!(!target.is_ancestor(&TreeNode::new(ObjectKind::Database, "other", ObjPath::db("other"))));
        assert!(!target.is_ancestor(&leaf(ObjectKind::Table, "orders", ObjPath::default())));
        assert!(!target.is_ancestor(&TreeNode::folder(FolderKind::Security, ObjPath::default())));
    }

    #[test]
    fn choosing_a_result_clears_filter_and_queues_reveal() {
        let id = Uuid::nil();
        let mut sidebar = SidebarState::default();
        sidebar.filter = "lc".into();
        sidebar.filter_text = "LC".into();
        sidebar.results_open = true;
        sidebar.results_selected = 3;
        sidebar.choose_result(id, ObjectKind::Database, "LC1023".into(), Some("LC1023".into()));
        assert!(sidebar.filter.is_empty());
        assert!(sidebar.filter_text.is_empty());
        assert!(!sidebar.results_open);
        assert_eq!(sidebar.results_selected, 0);
        assert!(sidebar.is_expanded(id, ROOT));
        let r = sidebar.reveal.as_ref().expect("reveal queued");
        assert_eq!(r.conn, id);
        assert_eq!(r.kind, ObjectKind::Database);
        assert_eq!(r.name, "LC1023");
        assert!(!r.scrolled);
    }

    #[test]
    fn hit_scoring_ranks_prefix_above_contains() {
        assert!(score_hit("lc", "lc") > score_hit("lc1023", "lc"));
        assert!(score_hit("lc1023", "lc") > score_hit("my_lc_db", "lc"));
        assert!(score_hit("my_lc_db", "lc") > score_hit("x", "lc"));
        assert_eq!(score_hit("lc", "lc"), 1000);
    }
}
