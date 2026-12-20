use std::cell::RefCell;
use std::rc::Rc;

mod asbru;
mod center;
mod login;
mod store;
mod tray;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{glib, gio, Application, ApplicationWindow};
use age::secrecy::SecretString;
use vte4::prelude::*;
use vte4::{PtyFlags, Terminal};

use store::Server;

const APP_ID: &str = "cloud.sadeem.SimpleSshManager";

/// Shared app state: the server list + the master password (for re-saving).
struct AppState {
    servers: Vec<Server>,
    /// Per-group settings (color), saved in the encrypted store.
    groups: store::Groups,
    password: SecretString,
    /// Collapsed group paths (this session only).
    collapsed: std::collections::HashSet<String>,
    /// Sidebar search text.
    filter: String,
}

type State = Rc<RefCell<AppState>>;

fn main() -> glib::ExitCode {
    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(|app| {
        // Launched again while running (e.g. from the app menu while hidden in
        // the tray): bring the existing window back instead of a second login.
        let windows = app.windows();
        if !windows.is_empty() {
            let main = windows.iter().find(|w| w.is::<ApplicationWindow>() && w.child().is_some());
            let w = main.or_else(|| windows.iter().find(|w| w.is_visible())).unwrap_or(&windows[0]);
            w.set_visible(true);
            w.unminimize();
            w.present();
            return;
        }
        // Build the main window first (centered by the WM), then run the login
        // dialog modal-and-transient to it so it centers on the main window.
        // Use the installed themed icon (matches APP_ID).
        gtk::Window::set_default_icon_name(APP_ID);
        let window = ApplicationWindow::builder()
            .application(app)
            .title("Simple SSH Manager")
            .icon_name(APP_ID)
            .default_width(900)
            .default_height(600)
            .build();
        center::center_on_monitor(&window);
        // Note: not presented yet — it's shown in build_ui() once it has content,
        // so it opens at full size instead of an empty minimum. login centers
        // itself via center.rs and uses this (unmapped) window only as its parent.

        let window_for_unlock = window.clone();
        login::show(&window, move |data, password| {
            let state: State = Rc::new(RefCell::new(AppState {
                servers: data.servers,
                groups: data.groups,
                password,
                collapsed: Default::default(),
                filter: String::new(),
            }));
            build_ui(&window_for_unlock, state);
        });
    });
    let code = app.run();
    store::flush_saves(); // don't exit with a save still in flight
    code
}

/// Populate the already-presented main window once the store is unlocked.
fn build_ui(window: &ApplicationWindow, state: State) {
    let notebook = gtk::Notebook::new();
    notebook.set_hexpand(true);
    notebook.set_vexpand(true);

    // Sidebar: a ListBox where group headers and server rows coexist.
    let list = gtk::ListBox::new();
    list.set_vexpand(true);
    let scroll = gtk::ScrolledWindow::builder().child(&list).vexpand(true).build();

    let add_btn = gtk::Button::with_label("Add Server");

    install_color_css();
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search servers…")
        .margin_top(6).margin_start(6).margin_end(6)
        .build();

    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 6);
    sidebar.set_width_request(220);
    sidebar.append(&search);
    sidebar.append(&scroll);
    sidebar.append(&add_btn);

    let split = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    split.append(&sidebar);
    split.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    split.append(&notebook);

    // Menu bar (Options) sits above the split.
    let menubar = build_menubar();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&menubar);
    root.append(&split);

    window.set_child(Some(&root));
    // Re-assert size: the window was presented empty (login covered it), so it
    // realized at its minimum. Restore the intended size now that it has content.
    window.set_default_size(900, 600);

    refresh_sidebar(&list, &state, window);
    install_menu_actions(window, &state, &list);

    // Open a tab when a server row is activated. Rows carry their server index
    // via the "server-index" data; group headers carry none.
    {
        let state = state.clone();
        let notebook = notebook.clone();
        let window = window.clone();
        list.connect_row_activated(move |list, row| {
            if let Some(idx) = row_server_index(row) {
                let st = state.borrow();
                if let Some(s) = st.servers.get(idx) {
                    open_terminal_tab(&notebook, s, server_color(&st, idx));
                }
            } else if let Some(path) = row_group_path(row) {
                // Header click: toggle collapse. Rebuild on idle so we don't
                // destroy the row from inside its own activation signal.
                {
                    let mut st = state.borrow_mut();
                    if !st.collapsed.remove(&path) {
                        st.collapsed.insert(path);
                    }
                }
                let (list, state, window) = (list.clone(), state.clone(), window.clone());
                glib::idle_add_local_once(move || refresh_sidebar(&list, &state, &window));
            }
        });
    }

    // Search: filter as you type; Enter opens the first match.
    {
        let state = state.clone();
        let list = list.clone();
        let window = window.clone();
        search.connect_search_changed(move |e| {
            state.borrow_mut().filter = e.text().to_string();
            refresh_sidebar(&list, &state, &window);
        });
    }
    {
        let state = state.clone();
        let list = list.clone();
        let notebook = notebook.clone();
        search.connect_activate(move |_| {
            let mut i = 0;
            while let Some(row) = list.row_at_index(i) {
                if let Some(idx) = row_server_index(&row) {
                    let st = state.borrow();
                    if let Some(s) = st.servers.get(idx) {
                        open_terminal_tab(&notebook, s, server_color(&st, idx));
                    }
                    break;
                }
                i += 1;
            }
        });
    }

    {
        let state = state.clone();
        let list = list.clone();
        let window = window.clone();
        add_btn.connect_clicked(move |_| {
            show_edit_dialog(&window, state.clone(), list.clone(), None);
        });
    }

    install_tray_and_close(window, &notebook);

    // Present now that the window has content + size, so it opens full-sized.
    window.present();
    // The login flow maps this window empty first, so it realizes at its minimum
    // and set_default_size won't grow it back. Force the size on the X surface
    // once the present's map has produced a surface (next idle tick).
    glib::idle_add_local_once({
        let window = window.clone();
        move || center::resize_x11(&window, 900, 600)
    });
}

/// Minimize-to-tray + confirm-on-quit.
///
/// The window's close button (X) hides the window to the tray instead of
/// quitting — reversible, so no prompt. Actually quitting (tray "Quit",
/// Options -> Exit) goes through `confirm_quit`, which asks first.
fn install_tray_and_close(window: &ApplicationWindow, notebook: &gtk::Notebook) {
    use std::cell::Cell;
    // Shared flag: close-request hides to tray unless we're really quitting.
    let quitting = Rc::new(Cell::new(false));

    // Close (X): hide to the tray when a tray host is showing our icon;
    // otherwise minimize, so the window is never hidden with no way back.
    let tray = tray::spawn(APP_ID);

    {
        let quitting = quitting.clone();
        let notebook = notebook.clone();
        window.connect_close_request(move |w| {
            if quitting.get() {
                return glib::Propagation::Proceed; // let the window close -> app exits
            }
            if tray::is_online() {
                w.set_visible(false); // hide to tray
            } else {
                w.minimize(); // no tray host -> taskbar
            }
            let _ = &notebook;
            glib::Propagation::Stop
        });
    }

    // Stash the quit path on the window so menu actions can reach it.
    {
        let window = window.clone();
        let notebook = notebook.clone();
        let quitting = quitting.clone();
        let quit = gio::SimpleAction::new("quit", None);
        quit.connect_activate({
            let window = window.clone();
            move |_, _| confirm_quit(&window, &notebook, &quitting)
        });
        window.add_action(&quit);
    }

    // Tray: keep the Handle alive for the app's lifetime by leaking it.
    if let Some((rx, handle)) = tray {
        Box::leak(Box::new(handle));
        let window = window.clone();
        let notebook = notebook.clone();
        let quitting = quitting.clone();
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                match msg {
                    tray::TrayMsg::Show => {
                        window.set_visible(true);
                        window.unminimize();
                        window.present();
                    }
                    tray::TrayMsg::Quit => confirm_quit(&window, &notebook, &quitting),
                }
            }
        });
    }
}

/// Ask before really quitting; warns if any tab still has a live SSH session.
fn confirm_quit(window: &ApplicationWindow, notebook: &gtk::Notebook, quitting: &Rc<std::cell::Cell<bool>>) {
    let active = (0..notebook.n_pages())
        .filter_map(|i| notebook.nth_page(Some(i)))
        .filter(tab_is_connected)
        .count();

    let msg = if active > 0 {
        format!("{active} connection(s) still open. Quit anyway?")
    } else {
        "Quit Simple SSH Manager?".to_string()
    };

    let dialog = gtk::Window::builder()
        .title("Quit")
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let label = gtk::Label::builder()
        .label(msg)
        .margin_top(16).margin_bottom(8).margin_start(16).margin_end(16)
        .build();
    let cancel = gtk::Button::with_label("Cancel");
    let confirm = gtk::Button::with_label("Quit");
    confirm.add_css_class("destructive-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&confirm);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&label);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    confirm.connect_clicked({
        let dialog = dialog.clone();
        let window = window.clone();
        let quitting = quitting.clone();
        move |_| {
            quitting.set(true);
            dialog.close();
            window.close(); // close-request now proceeds -> app exits
        }
    });
    dialog.present();
}

/// Build the menu bar: Options (Add / Change Master Password / Exit) and Help (About).
fn build_menubar() -> gtk::PopoverMenuBar {
    let options = gio::Menu::new();
    let servers = gio::Menu::new();
    servers.append(Some("Add Server"), Some("win.add-server"));
    servers.append(Some("Import from Ásbrú…"), Some("win.import-asbru"));
    options.append_section(None, &servers);
    let backup = gio::Menu::new();
    backup.append(Some("Export Backup…"), Some("win.export-backup"));
    backup.append(Some("Import Backup…"), Some("win.import-backup"));
    options.append_section(None, &backup);
    let app = gio::Menu::new();
    app.append(Some("Change Master Password"), Some("win.change-master"));
    app.append(Some("Exit"), Some("win.exit"));
    options.append_section(None, &app);

    let help = gio::Menu::new();
    help.append(Some("About"), Some("win.about"));

    let menu = gio::Menu::new();
    menu.append_submenu(Some("Options"), &options);
    menu.append_submenu(Some("Help"), &help);
    gtk::PopoverMenuBar::from_model(Some(&menu))
}

/// Wire the win.* actions referenced by the menu bar.
fn install_menu_actions(window: &ApplicationWindow, state: &State, list: &gtk::ListBox) {
    let add = gio::SimpleAction::new("add-server", None);
    add.connect_activate({
        let window = window.clone();
        let state = state.clone();
        let list = list.clone();
        move |_, _| show_edit_dialog(&window, state.clone(), list.clone(), None)
    });
    window.add_action(&add);

    let import = gio::SimpleAction::new("import-asbru", None);
    import.connect_activate({
        let window = window.clone();
        let state = state.clone();
        let list = list.clone();
        move |_, _| import_asbru(&window, state.clone(), list.clone())
    });
    window.add_action(&import);

    let export_b = gio::SimpleAction::new("export-backup", None);
    export_b.connect_activate({
        let window = window.clone();
        let state = state.clone();
        move |_, _| export_backup(&window, state.clone())
    });
    window.add_action(&export_b);

    let import_b = gio::SimpleAction::new("import-backup", None);
    import_b.connect_activate({
        let window = window.clone();
        let state = state.clone();
        let list = list.clone();
        move |_, _| import_backup(&window, state.clone(), list.clone())
    });
    window.add_action(&import_b);

    let change = gio::SimpleAction::new("change-master", None);
    change.connect_activate({
        let window = window.clone();
        let state = state.clone();
        move |_, _| show_change_master_dialog(&window, state.clone())
    });
    window.add_action(&change);

    let exit = gio::SimpleAction::new("exit", None);
    exit.connect_activate({
        let window = window.clone();
        move |_, _| { let _ = gtk::prelude::WidgetExt::activate_action(&window, "win.quit", None); }
    });
    window.add_action(&exit);

    let about = gio::SimpleAction::new("about", None);
    about.connect_activate({
        let window = window.clone();
        move |_, _| show_about_dialog(&window)
    });
    window.add_action(&about);
}

/// Help -> About: short description on the main page; email/repo under Credits.
fn show_about_dialog(parent: &ApplicationWindow) {
    let about = gtk::AboutDialog::builder()
        .transient_for(parent)
        .modal(true)
        .program_name("Simple SSH Manager")
        .logo_icon_name(APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .comments("A simple SSH connection manager with an encrypted server store, grouped hosts, and an embedded terminal.")
        .authors(vec!["Mohamed Fawzy".to_string()])
        .website("https://sadeem.cloud")
        .website_label("https://sadeem.cloud")
        .build();
    // Email and repo live in the Credits tab to keep the main page short.
    about.add_credit_section("Email", &["mf.elsaigh@gmail.com"]);
    about.add_credit_section("Repository", &["https://github.com/mf-elsaigh/simple-ssh-manager.git"]);
    center::center_on_monitor(&about);
    about.present();
}

/// Change the master password: re-encrypt the store under a new passphrase.
fn show_change_master_dialog(parent: &ApplicationWindow, state: State) {
    let dialog = gtk::Window::builder()
        .title("Change Master Password")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();

    let current = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    let new1 = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    let new2 = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    let status = gtk::Label::new(None);
    status.add_css_class("error");

    let grid = gtk::Grid::builder()
        .row_spacing(6).column_spacing(6)
        .margin_top(12).margin_bottom(8).margin_start(12).margin_end(12).build();
    grid.attach(&gtk::Label::builder().label("Current password").xalign(0.0).build(), 0, 0, 1, 1);
    grid.attach(&current, 1, 0, 1, 1);
    grid.attach(&gtk::Label::builder().label("New password").xalign(0.0).build(), 0, 1, 1, 1);
    grid.attach(&new1, 1, 1, 1, 1);
    grid.attach(&gtk::Label::builder().label("Confirm").xalign(0.0).build(), 0, 2, 1, 1);
    grid.attach(&new2, 1, 2, 1, 1);

    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("Change");
    ok.add_css_class("suggested-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&ok);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&grid);
    content.append(&status);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    ok.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            use age::secrecy::ExposeSecret;
            let cur = current.text().to_string();
            if cur != state.borrow().password.expose_secret() {
                status.set_text("Current password is incorrect.");
                current.set_text("");
                current.grab_focus();
                return;
            }
            let p1 = new1.text().to_string();
            let p2 = new2.text().to_string();
            if p1.is_empty() {
                status.set_text("Password cannot be empty.");
                return;
            }
            if p1 != p2 {
                status.set_text("Passwords do not match.");
                return;
            }
            let secret = SecretString::from(p1);
            let mut st = state.borrow_mut();
            st.password = secret;
            save_servers(&st); // re-encrypts under the new password
            dialog.close();
        }
    });
    dialog.present();
}

/// Sidebar rebuild context: wires a right-click Edit/Delete menu onto each server row.
#[derive(Clone)]
struct RowCtx {
    state: State,
    window: ApplicationWindow,
    list: gtk::ListBox,
}

fn rebuild_list_ctx(list: &gtk::ListBox, st: &AppState, ctx: Option<RowCtx>) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    let q = st.filter.trim().to_lowercase();
    let searching = !q.is_empty();
    // While searching, show every match regardless of collapsed groups.
    let hidden = |path: &str, inclusive: bool| !searching && is_hidden(&st.collapsed, path, inclusive);
    let visible: Vec<usize> = (0..st.servers.len())
        .filter(|&i| !searching || server_matches(&st.servers[i], &q))
        .collect();

    // Group paths in tree order, so every subgroup sits right under its parent.
    let mut groups: Vec<String> = Vec::new();
    for &i in &visible {
        let g = group_name(&st.servers[i]);
        if !groups.contains(&g) {
            groups.push(g);
        }
    }
    sort_tree(&mut groups, &st.groups);
    // Menu models are shared; each row supplies its own actions.
    let server_menu = server_menu_model();
    let group_menu = group_menu_model();
    // Track which header path segments are already drawn, so a shared parent
    // (e.g. "catg1") is shown once above its subgroups.
    let mut drawn: Vec<String> = Vec::new();
    for g in &groups {
        for (label, depth) in headers_to_draw(g, &mut drawn) {
            let path = g.split('/').take(depth + 1).collect::<Vec<_>>().join("/");
            if hidden(&path, false) {
                continue;
            }
            let collapsed = !searching && st.collapsed.contains(&path);
            let color = effective_color(&st.groups, &path);
            let row = append_header(list, &label, depth, &path, collapsed, color);
            if let Some(ctx) = &ctx {
                attach_group_menu(&row, path, ctx.clone(), &group_menu);
            }
        }
        if hidden(g, true) {
            continue;
        }
        // Servers sit one level deeper than their deepest group header.
        let server_depth = g.split('/').count();
        let group_color = effective_color(&st.groups, g);
        let mut members: Vec<usize> = visible.iter().copied().filter(|&i| group_name(&st.servers[i]) == *g).collect();
        members.sort_by_key(|&i| st.servers[i].name.to_lowercase());
        for idx in members {
            let s = &st.servers[idx];
            let color = valid_color(&s.color).or(group_color);
            let row = append_server_row(list, idx, &s.name, server_depth, color);
            if let Some(ctx) = &ctx {
                attach_row_menu(&row, idx, ctx.clone(), &server_menu);
            }
        }
    }
}

/// True if `path` sits inside a collapsed group (or is one, when `inclusive`).
fn is_hidden(collapsed: &std::collections::HashSet<String>, path: &str, inclusive: bool) -> bool {
    collapsed
        .iter()
        .any(|c| (inclusive && path == c) || path.starts_with(&format!("{c}/")))
}

/// Case-insensitive match of an already-lowercased query on name/host/user/group.
fn server_matches(s: &Server, q: &str) -> bool {
    [&s.name, &s.host, &s.user, &s.group]
        .iter()
        .any(|f| f.to_lowercase().contains(q))
}

/// Group color tags: (id, menu label, CSS color).
const COLORS: &[(&str, &str, &str)] = &[
    ("red", "Red", "#e01b24"),
    ("orange", "Orange", "#ff7800"),
    ("yellow", "Yellow", "#e5a50a"),
    ("green", "Green", "#2ec27e"),
    ("blue", "Blue", "#3584e4"),
    ("purple", "Purple", "#9141ac"),
];

fn install_color_css() {
    let mut css = String::new();
    for (id, _, hex) in COLORS {
        css.push_str(&format!(".tag-{id} {{ color: {hex}; }}\n"));
        css.push_str(&format!(".strip-{id} {{ background-color: {hex}; min-height: 4px; }}\n"));
    }
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&css);
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Sort group paths as a tree: by path segments, case-insensitive, with the
/// implicit "Ungrouped" bucket last.
fn sort_tree(groups: &mut [String], meta: &store::Groups) {
    groups.sort_by_cached_key(|g| {
        let parts: Vec<&str> = g.split('/').collect();
        let key: Vec<(i64, String)> = (1..=parts.len())
            .map(|i| sibling_key(meta, &parts[..i].join("/")))
            .collect();
        (g == "Ungrouped", key)
    });
}

/// Sort key of a group among its siblings: manual order, then name.
fn sibling_key(meta: &store::Groups, path: &str) -> (i64, String) {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    (meta.get(path).map(|m| m.order).unwrap_or(0), name)
}

fn parent_path(p: &str) -> &str {
    p.rsplit_once('/').map(|(a, _)| a).unwrap_or("")
}

#[derive(Clone, Copy)]
enum Move {
    Top,
    Up,
    Down,
}

/// Reorder `path` among its sibling groups and renumber them.
fn move_group(servers: &[Server], meta: &mut store::Groups, path: &str, mv: Move) {
    let parent = parent_path(path);
    let mut sibs: Vec<String> = all_group_paths(servers)
        .into_iter()
        .filter(|g| parent_path(g) == parent)
        .collect();
    sibs.sort_by_cached_key(|g| sibling_key(meta, g));
    let Some(i) = sibs.iter().position(|g| g == path) else { return };
    let j = match mv {
        Move::Top => 0,
        Move::Up => i.saturating_sub(1),
        Move::Down => (i + 1).min(sibs.len() - 1),
    };
    let item = sibs.remove(i);
    sibs.insert(j, item);
    for (k, g) in sibs.into_iter().enumerate() {
        meta.entry(g).or_default().order = k as i64;
    }
}

/// Effective color id of server `idx`: its own, else its group's.
fn server_color(st: &AppState, idx: usize) -> Option<&'static str> {
    let s = st.servers.get(idx)?;
    let id = valid_color(&s.color).or_else(|| effective_color(&st.groups, &group_name(s)))?;
    COLORS.iter().find(|c| c.0 == id).map(|c| c.0)
}

fn color_hex(id: &str) -> Option<&'static str> {
    COLORS.iter().find(|c| c.0 == id).map(|c| c.2)
}

/// `c` if it is a known color id.
fn valid_color(c: &str) -> Option<&str> {
    COLORS.iter().any(|(id, _, _)| *id == c).then_some(c)
}

/// "Color" submenu whose items fire `<prefix>.color` with the color id.
fn color_submenu(prefix: &str) -> gio::Menu {
    let colors = gio::Menu::new();
    let action = format!("{prefix}.color");
    for (id, label, _) in COLORS {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(&action), Some(&id.to_variant()));
        colors.append_item(&item);
    }
    let none = gio::MenuItem::new(Some("No Color"), None);
    none.set_action_and_target_value(Some(&action), Some(&"".to_variant()));
    colors.append_item(&none);
    colors
}

fn server_menu_model() -> gio::Menu {
    let model = gio::Menu::new();
    model.append(Some("Edit"), Some("row.edit"));
    model.append(Some("Copy Password"), Some("row.copy-password"));
    model.append_submenu(Some("Color"), &color_submenu("row"));
    model.append(Some("Delete"), Some("row.delete"));
    model
}

fn group_menu_model() -> gio::Menu {
    let model = gio::Menu::new();
    model.append(Some("Rename / Move Group…"), Some("group.edit"));
    model.append_submenu(Some("Color"), &color_submenu("group"));
    let order = gio::Menu::new();
    order.append(Some("Move to Top"), Some("group.top"));
    order.append(Some("Move Up"), Some("group.up"));
    order.append(Some("Move Down"), Some("group.down"));
    model.append_section(None, &order);
    let danger = gio::Menu::new();
    danger.append(Some("Delete Group"), Some("group.delete"));
    model.append_section(None, &danger);
    model
}

/// Right-click shows `model` at the pointer. The popover is created on demand
/// (building one per row on every refresh made the sidebar sluggish).
fn attach_popup_menu(row: &gtk::ListBoxRow, model: &gio::Menu) {
    let model = model.clone();
    let row_weak = row.downgrade();
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
    gesture.connect_pressed(move |_, _, x, y| {
        let Some(row) = row_weak.upgrade() else { return };
        let popover = gtk::PopoverMenu::from_model(Some(&model));
        popover.set_has_arrow(false);
        popover.set_parent(&row);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        // Unparent after the click that closed it has finished (and fired its action).
        popover.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        popover.popup();
    });
    row.add_controller(gesture);
}

/// Color of `path` or its nearest colored ancestor group.
fn effective_color<'a>(groups: &'a store::Groups, path: &str) -> Option<&'a str> {
    let parts: Vec<&str> = path.split('/').collect();
    (1..=parts.len()).rev().find_map(|i| {
        groups
            .get(&parts[..i].join("/"))
            .map(|m| m.color.as_str())
            .filter(|c| COLORS.iter().any(|(id, _, _)| id == c))
    })
}

/// If `p` is `from` or inside it, the same path re-rooted under `to`.
fn rename_path(p: &str, from: &str, to: &str) -> Option<String> {
    if p == from {
        Some(to.to_string())
    } else {
        p.strip_prefix(&format!("{from}/")).map(|rest| format!("{to}/{rest}"))
    }
}

/// Headers (label, depth) that need drawing for group path `g`, given the set of
/// already-drawn paths. Pushes newly drawn paths into `drawn`.
fn headers_to_draw(g: &str, drawn: &mut Vec<String>) -> Vec<(String, usize)> {
    let parts: Vec<&str> = g.split('/').collect();
    let mut out = Vec::new();
    for depth in 0..parts.len() {
        let path = parts[..=depth].join("/");
        if !drawn.contains(&path) {
            out.push((parts[depth].to_string(), depth));
            drawn.push(path);
        }
    }
    out
}

#[cfg(test)]
mod group_tests {
    use super::{all_group_paths, effective_color, headers_to_draw, in_group, is_hidden, regroup, rename_path};
    use crate::store::Server;

    #[test]
    fn exit_code_decodes_wait_status() {
        assert_eq!(super::exit_code(255 << 8), Some(255)); // ssh connection error
        assert_eq!(super::exit_code(0), Some(0));
        assert_eq!(super::exit_code(9), None); // killed by SIGKILL
    }

    #[test]
    fn in_group_matches_subgroups_only() {
        let s = |g: &str| Server { group: g.into(), ..Default::default() };
        assert!(in_group(&s("prod"), "prod"));
        assert!(in_group(&s("prod / db"), "prod"));
        assert!(!in_group(&s("production"), "prod"));
        assert!(!in_group(&s("prod"), "prod/db"));
        assert!(in_group(&s(""), "Ungrouped"));
    }

    #[test]
    fn tree_sort_keeps_children_under_parent() {
        let mut g: Vec<String> = ["Sadeem", "Ungrouped", "Clients/Raqamia", "Sadeem/SAAS", "Clients", "Clients/Masrya", "Sadeem/SAAS/Docker"]
            .iter().map(|s| s.to_string()).collect();
        let mut meta = crate::store::Groups::new();
        super::sort_tree(&mut g, &meta);
        assert_eq!(g, ["Clients", "Clients/Masrya", "Clients/Raqamia", "Sadeem", "Sadeem/SAAS", "Sadeem/SAAS/Docker", "Ungrouped"]);

        // Move Sadeem to the top: its whole subtree follows it.
        let servers: Vec<Server> = ["Clients", "Raqamia", "Sadeem/SAAS"]
            .iter().map(|g| Server { group: g.to_string(), ..Default::default() }).collect();
        super::move_group(&servers, &mut meta, "Sadeem", super::Move::Top);
        super::sort_tree(&mut g, &meta);
        assert_eq!(g, ["Sadeem", "Sadeem/SAAS", "Sadeem/SAAS/Docker", "Clients", "Clients/Masrya", "Clients/Raqamia", "Ungrouped"]);
        super::move_group(&servers, &mut meta, "Clients", super::Move::Down);
        assert!(meta["Clients"].order > meta["Raqamia"].order);
    }

    #[test]
    fn mix_colors() {
        assert_eq!(super::mix("#000000", "#ffffff", 0.5), "#808080");
        assert_eq!(super::mix("#1e1e1e", "#e01b24", 0.0), "#1e1e1e");
    }

    #[test]
    fn collapse_hides_descendants() {
        let c: std::collections::HashSet<String> = ["a/b".to_string()].into();
        assert!(!is_hidden(&c, "a/b", false)); // header itself stays
        assert!(is_hidden(&c, "a/b", true)); // its servers hide
        assert!(is_hidden(&c, "a/b/c", false));
        assert!(!is_hidden(&c, "a/bc", true));
    }

    #[test]
    fn color_inherits_and_renames() {
        let mut g = crate::store::Groups::new();
        g.insert("a".into(), crate::store::GroupMeta { color: "red".into(), order: 0 });
        g.insert("a/b".into(), crate::store::GroupMeta { color: "blue".into(), order: 0 });
        assert_eq!(effective_color(&g, "a/x/y"), Some("red"));
        assert_eq!(effective_color(&g, "a/b/c"), Some("blue"));
        assert_eq!(effective_color(&g, "z"), None);
        assert_eq!(rename_path("a/b/c", "a/b", "x"), Some("x/c".into()));
        assert_eq!(rename_path("a/bc", "a/b", "x"), None);
    }

    #[test]
    fn regroup_moves_subtree() {
        let s = |g: &str| Server { group: g.into(), ..Default::default() };
        let mut v = vec![s("a/b"), s("a / b / c"), s("a/bc"), s("x")];
        // rename a/b -> a/B
        assert_eq!(regroup(&mut v, "a/b", "a/B"), 2);
        assert_eq!(v[0].group, "a/B");
        assert_eq!(v[1].group, "a/B/c");
        assert_eq!(v[2].group, "a/bc");
        // move a/B under x
        regroup(&mut v, "a/B", "x/B");
        assert_eq!(v[1].group, "x/B/c");
        assert_eq!(all_group_paths(&v), vec!["a", "a/bc", "x", "x/B", "x/B/c"]);
    }

    #[test]
    fn nested_parent_drawn_once() {
        let mut drawn = Vec::new();
        // First subgroup draws both levels.
        assert_eq!(
            headers_to_draw("catg1/subcatg1", &mut drawn),
            vec![("catg1".to_string(), 0), ("subcatg1".to_string(), 1)]
        );
        // Sibling subgroup reuses the parent header.
        assert_eq!(
            headers_to_draw("catg1/subcatg2", &mut drawn),
            vec![("subcatg2".to_string(), 1)]
        );
        // Unrelated top-level group.
        assert_eq!(
            headers_to_draw("other", &mut drawn),
            vec![("other".to_string(), 0)]
        );
    }
}

/// Right-click on a server row -> Edit / Copy Password / Color / Delete.
fn attach_row_menu(row: &gtk::ListBoxRow, idx: usize, ctx: RowCtx, model: &gio::Menu) {
    // Per-row action group so each row's actions target its own index.
    let actions = gio::SimpleActionGroup::new();
    let edit = gio::SimpleAction::new("edit", None);
    edit.connect_activate({
        let ctx = ctx.clone();
        move |_, _| show_edit_dialog(&ctx.window, ctx.state.clone(), ctx.list.clone(), Some(idx))
    });
    let delete = gio::SimpleAction::new("delete", None);
    delete.connect_activate({
        let ctx = ctx.clone();
        move |_, _| confirm_delete(&ctx.window, ctx.state.clone(), ctx.list.clone(), idx)
    });
    let copy_pw = gio::SimpleAction::new("copy-password", None);
    copy_pw.set_enabled(
        ctx.state.borrow().servers.get(idx).is_some_and(|s| !s.password.is_empty()),
    );
    copy_pw.connect_activate({
        let ctx = ctx.clone();
        move |_, _| {
            let st = ctx.state.borrow();
            if let Some(s) = st.servers.get(idx) {
                ctx.window.clipboard().set_text(&s.password);
            }
        }
    });
    let color = gio::SimpleAction::new("color", Some(glib::VariantTy::STRING));
    color.connect_activate(move |_, v| {
        let c = v.and_then(|v| v.get::<String>()).unwrap_or_default();
        {
            let mut st = ctx.state.borrow_mut();
            if let Some(s) = st.servers.get_mut(idx) {
                s.color = c;
            }
            save_servers(&st);
        }
        let ctx = ctx.clone();
        glib::idle_add_local_once(move || refresh_sidebar(&ctx.list, &ctx.state, &ctx.window));
    });
    actions.add_action(&edit);
    actions.add_action(&copy_pw);
    actions.add_action(&delete);
    actions.add_action(&color);
    row.insert_action_group("row", Some(&actions));
    attach_popup_menu(row, model);
}

/// Modal yes/no dialog with a destructive confirm button.
fn confirm_destructive(
    parent: &ApplicationWindow,
    title: &str,
    message: &str,
    confirm_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = gtk::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let label = gtk::Label::builder()
        .label(message)
        .wrap(true)
        .max_width_chars(50)
        .margin_top(16).margin_bottom(8).margin_start(16).margin_end(16)
        .build();
    let cancel = gtk::Button::with_label("Cancel");
    let confirm = gtk::Button::with_label(confirm_label);
    confirm.add_css_class("destructive-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&confirm);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&label);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    confirm.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            on_confirm();
            dialog.close();
        }
    });
    cancel.grab_focus();
    dialog.present();
}

/// Confirm then delete server `idx`.
fn confirm_delete(parent: &ApplicationWindow, state: State, list: gtk::ListBox, idx: usize) {
    let name = state.borrow().servers.get(idx).map(|s| s.name.clone()).unwrap_or_default();
    let window = parent.clone();
    confirm_destructive(parent, "Delete Server", &format!("Delete \"{name}\"?"), "Delete", move || {
        {
            let mut st = state.borrow_mut();
            if idx < st.servers.len() {
                st.servers.remove(idx);
                save_servers(&st);
            }
        }
        refresh_sidebar(&list, &state, &window);
    });
}

/// True if `s` is in group `path` or any of its subgroups.
fn in_group(s: &Server, path: &str) -> bool {
    let g = group_name(s);
    g == path || g.starts_with(&format!("{path}/"))
}

/// Right-click on a group header -> Delete Group.
fn attach_group_menu(row: &gtk::ListBoxRow, path: String, ctx: RowCtx, model: &gio::Menu) {
    let actions = gio::SimpleActionGroup::new();
    let edit = gio::SimpleAction::new("edit", None);
    edit.connect_activate({
        let ctx = ctx.clone();
        let path = path.clone();
        move |_, _| show_group_dialog(&ctx.window, ctx.state.clone(), ctx.list.clone(), path.clone())
    });
    let delete = gio::SimpleAction::new("delete", None);
    delete.connect_activate({
        let ctx = ctx.clone();
        let path = path.clone();
        move |_, _| confirm_delete_group(&ctx.window, ctx.state.clone(), ctx.list.clone(), path.clone())
    });
    let color = gio::SimpleAction::new("color", Some(glib::VariantTy::STRING));
    color.connect_activate({
        let ctx = ctx.clone();
        let path = path.clone();
        move |_, v| {
            let c = v.and_then(|v| v.get::<String>()).unwrap_or_default();
            {
                let mut st = ctx.state.borrow_mut();
                st.groups.entry(path.clone()).or_default().color = c;
                save_servers(&st);
            }
            let ctx = ctx.clone();
            glib::idle_add_local_once(move || refresh_sidebar(&ctx.list, &ctx.state, &ctx.window));
        }
    });
    for (name, mv) in [("top", Move::Top), ("up", Move::Up), ("down", Move::Down)] {
        let a = gio::SimpleAction::new(name, None);
        let ctx = ctx.clone();
        let path = path.clone();
        a.connect_activate(move |_, _| {
            {
                let mut st = ctx.state.borrow_mut();
                let st = &mut *st;
                move_group(&st.servers, &mut st.groups, &path, mv);
                save_servers(st);
            }
            let ctx = ctx.clone();
            glib::idle_add_local_once(move || refresh_sidebar(&ctx.list, &ctx.state, &ctx.window));
        });
        actions.add_action(&a);
    }
    actions.add_action(&edit);
    actions.add_action(&delete);
    actions.add_action(&color);
    row.insert_action_group("group", Some(&actions));
    attach_popup_menu(row, model);
}

/// Move every server in group `from` (and its subgroups) under `to`, keeping
/// the subgroup structure. Returns how many servers changed.
fn regroup(servers: &mut [Server], from: &str, to: &str) -> usize {
    let mut n = 0;
    for s in servers.iter_mut().filter(|s| in_group(s, from)) {
        let g = group_name(s);
        s.group = format!("{to}{}", &g[from.len()..]);
        n += 1;
    }
    n
}

/// Every group path that exists (including intermediate parents), sorted.
fn all_group_paths(servers: &[Server]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in servers.iter().filter(|s| !s.group.trim().is_empty()) {
        let g = group_name(s);
        let parts: Vec<&str> = g.split('/').collect();
        for i in 1..=parts.len() {
            let p = parts[..i].join("/");
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Rename a group and/or move it under another parent.
fn show_group_dialog(parent: &ApplicationWindow, state: State, list: gtk::ListBox, path: String) {
    let (cur_parent, cur_name) = match path.rsplit_once('/') {
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => (String::new(), path.clone()),
    };

    let dialog = gtk::Window::builder()
        .title("Rename / Move Group")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();

    let name = gtk::Entry::builder().text(&cur_name).hexpand(true).build();

    // Parent choices: top level + every group that isn't this one or inside it.
    let mut parents = vec![String::new()];
    parents.extend(
        all_group_paths(&state.borrow().servers)
            .into_iter()
            .filter(|g| *g != path && !g.starts_with(&format!("{path}/"))),
    );
    let labels: Vec<&str> = parents
        .iter()
        .map(|p| if p.is_empty() { "(Top level)" } else { p.as_str() })
        .collect();
    let parent_dd = gtk::DropDown::from_strings(&labels);
    parent_dd.set_enable_search(true);
    let sel = parents.iter().position(|p| *p == cur_parent).unwrap_or(0);
    parent_dd.set_selected(sel as u32);

    let status = gtk::Label::new(None);
    status.add_css_class("error");

    let grid = gtk::Grid::builder()
        .row_spacing(6).column_spacing(6)
        .margin_top(12).margin_bottom(8).margin_start(12).margin_end(12).build();
    grid.attach(&gtk::Label::builder().label("Name").xalign(0.0).build(), 0, 0, 1, 1);
    grid.attach(&name, 1, 0, 1, 1);
    grid.attach(&gtk::Label::builder().label("Parent").xalign(0.0).build(), 0, 1, 1, 1);
    grid.attach(&parent_dd, 1, 1, 1, 1);

    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("Save");
    ok.add_css_class("suggested-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&ok);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&grid);
    content.append(&status);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    let window = parent.clone();
    ok.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            let n = name.text().trim().to_string();
            if n.is_empty() {
                status.set_text("Name cannot be empty.");
                return;
            }
            if n.contains('/') {
                status.set_text("Name cannot contain '/'. Use Parent to nest it.");
                return;
            }
            let par = parents.get(parent_dd.selected() as usize).cloned().unwrap_or_default();
            let new_path = if par.is_empty() { n } else { format!("{par}/{n}") };
            if new_path != path {
                {
                    let mut st = state.borrow_mut();
                    regroup(&mut st.servers, &path, &new_path);
                    let old_meta = std::mem::take(&mut st.groups);
                    for (k, v) in old_meta {
                        let k = rename_path(&k, &path, &new_path).unwrap_or(k);
                        st.groups.entry(k).or_insert(v);
                    }
                    st.collapsed = std::mem::take(&mut st.collapsed)
                        .into_iter()
                        .map(|k| rename_path(&k, &path, &new_path).unwrap_or(k))
                        .collect();
                    save_servers(&st);
                }
                refresh_sidebar(&list, &state, &window);
            }
            dialog.close();
        }
    });
    dialog.present();
}

/// Confirm then delete group `path`, its subgroups and every server in them.
fn confirm_delete_group(parent: &ApplicationWindow, state: State, list: gtk::ListBox, path: String) {
    let count = state.borrow().servers.iter().filter(|s| in_group(s, &path)).count();
    let msg = format!(
        "Delete group \"{path}\" and its subgroups?\n\n\
         This permanently removes {count} server(s) in it."
    );
    let window = parent.clone();
    confirm_destructive(parent, "Delete Group", &msg, "Delete Group", move || {
        {
            let mut st = state.borrow_mut();
            st.servers.retain(|s| !in_group(s, &path));
            st.groups.retain(|k, _| rename_path(k, &path, "").is_none());
            save_servers(&st);
        }
        refresh_sidebar(&list, &state, &window);
    });
}

/// Helper: the ApplicationWindow a transient dialog belongs to.
fn dialog_parent(dialog: &gtk::Window) -> ApplicationWindow {
    dialog.transient_for()
        .and_then(|w| w.downcast::<ApplicationWindow>().ok())
        .expect("dialog has an ApplicationWindow parent")
}

/// Rebuild the sidebar with context menus intact.
fn refresh_sidebar(list: &gtk::ListBox, state: &State, window: &ApplicationWindow) {
    let ctx = RowCtx { state: state.clone(), window: window.clone(), list: list.clone() };
    rebuild_list_ctx(list, &state.borrow(), Some(ctx));
}

/// Normalized group path: trims each "a / b" segment; empty => "Ungrouped".
fn group_name(s: &Server) -> String {
    let parts: Vec<&str> = s.group.split('/').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        "Ungrouped".to_string()
    } else {
        parts.join("/")
    }
}

/// Indent in pixels per nesting level.
const INDENT: i32 = 14;

/// A colored dot for a group color tag (or None).
fn color_dot(color: Option<&str>) -> Option<gtk::Label> {
    color.map(|c| {
        let dot = gtk::Label::new(Some("●"));
        dot.add_css_class(&format!("tag-{c}"));
        dot
    })
}

fn append_header(
    list: &gtk::ListBox,
    name: &str,
    depth: usize,
    path: &str,
    collapsed: bool,
    color: Option<&str>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_selectable(false);
    row.set_activatable(true); // click toggles collapse
    row.set_tooltip_text(Some(if collapsed { "Click to expand" } else { "Click to collapse" }));
    unsafe { row.set_data("group-path", path.to_string()) };

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_top(8).margin_bottom(2)
        .margin_start(6 + depth as i32 * INDENT).margin_end(6)
        .build();
    let arrow = gtk::Image::from_icon_name(if collapsed { "pan-end-symbolic" } else { "pan-down-symbolic" });
    arrow.add_css_class("dim-label");
    content.append(&arrow);
    if let Some(dot) = color_dot(color) {
        content.append(&dot);
    }
    let label = gtk::Label::builder().label(name).xalign(0.0).build();
    label.add_css_class("heading");
    match color {
        Some(c) => label.add_css_class(&format!("tag-{c}")),
        None => label.add_css_class("dim-label"),
    }
    content.append(&label);
    row.set_child(Some(&content));
    list.append(&row);
    row
}

fn append_server_row(
    list: &gtk::ListBox,
    server_index: usize,
    name: &str,
    depth: usize,
    color: Option<&str>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    // Tag the row with its index into the servers Vec.
    unsafe { row.set_data("server-index", server_index) };
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_top(6).margin_bottom(6)
        .margin_start(6 + depth as i32 * INDENT).margin_end(8)
        .build();
    if let Some(dot) = color_dot(color) {
        content.append(&dot);
    }
    content.append(&gtk::Label::builder().label(name).xalign(0.0).build());
    row.set_child(Some(&content));
    list.append(&row);
    row
}

fn row_server_index(row: &gtk::ListBoxRow) -> Option<usize> {
    unsafe { row.data::<usize>("server-index").map(|p| *p.as_ref()) }
}

fn row_group_path(row: &gtk::ListBoxRow) -> Option<String> {
    unsafe { row.data::<String>("group-path").map(|p| p.as_ref().clone()) }
}

/// Persist the current server list; log on failure rather than silently dropping data.
fn save_servers(st: &AppState) {
    store::save_async(&st.servers, &st.groups, &st.password);
}

fn show_message(parent: &ApplicationWindow, title: &str, detail: &str) {
    gtk::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .build()
        .show(Some(parent));
}

fn age_filters() -> gio::ListStore {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("SSH Manager backup (*.age)"));
    filter.add_pattern("*.age");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    filters
}

/// Options -> Export Backup: write the servers + group settings to a file,
/// encrypted with the current master password.
fn export_backup(parent: &ApplicationWindow, state: State) {
    let date = glib::DateTime::now_local()
        .ok()
        .and_then(|d| d.format("%Y-%m-%d").ok())
        .map(|d| d.to_string())
        .unwrap_or_default();
    let file_dialog = gtk::FileDialog::builder()
        .title("Export Backup")
        .initial_name(format!("ssh-manager-backup-{date}.age"))
        .filters(&age_filters())
        .build();
    let window = parent.clone();
    file_dialog.save(Some(parent), gio::Cancellable::NONE, move |res| {
        let Ok(file) = res else { return };
        let Some(path) = file.path() else { return };
        let (servers, groups, pw) = {
            let st = state.borrow();
            (st.servers.clone(), st.groups.clone(), st.password.clone())
        };
        let count = servers.len();
        // Encryption is slow (scrypt); keep it off the UI thread.
        glib::spawn_future_local(async move {
            let shown = path.display().to_string();
            let r = gio::spawn_blocking(move || store::export_backup(&path, &servers, &groups, &pw)).await;
            match r {
                Ok(Ok(())) => show_message(
                    &window,
                    "Backup Exported",
                    &format!("Saved {count} server(s) to\n{shown}\n\nIt is encrypted with your current master password — you'll need that password to import it."),
                ),
                Ok(Err(e)) => show_message(&window, "Export Failed", &e.to_string()),
                Err(_) => show_message(&window, "Export Failed", "Unexpected error."),
            }
        });
    });
}

/// Options -> Import Backup: pick a backup (or a copied servers.age), unlock it
/// with its password, then merge into or replace the current servers.
fn import_backup(parent: &ApplicationWindow, state: State, list: gtk::ListBox) {
    let file_dialog = gtk::FileDialog::builder()
        .title("Import Backup")
        .filters(&age_filters())
        .build();
    let window = parent.clone();
    file_dialog.open(Some(parent), gio::Cancellable::NONE, move |res| {
        let Ok(file) = res else { return };
        let Some(path) = file.path() else { return };
        show_import_backup_dialog(&window, state.clone(), list.clone(), path);
    });
}

fn show_import_backup_dialog(parent: &ApplicationWindow, state: State, list: gtk::ListBox, path: std::path::PathBuf) {
    let dialog = gtk::Window::builder()
        .title("Import Backup")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let file_label = gtk::Label::builder()
        .label(path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    let pw = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .placeholder_text("Master password of the backup")
        .activates_default(true)
        .hexpand(true)
        .build();
    let mode = gtk::DropDown::from_strings(&[
        "Merge — add servers not already here",
        "Replace — delete current servers first",
    ]);
    let status = gtk::Label::new(None);
    status.add_css_class("error");

    let grid = gtk::Grid::builder()
        .row_spacing(6).column_spacing(6)
        .margin_top(12).margin_bottom(8).margin_start(12).margin_end(12).build();
    grid.attach(&gtk::Label::builder().label("File").xalign(0.0).build(), 0, 0, 1, 1);
    grid.attach(&file_label, 1, 0, 1, 1);
    grid.attach(&gtk::Label::builder().label("Password").xalign(0.0).build(), 0, 1, 1, 1);
    grid.attach(&pw, 1, 1, 1, 1);
    grid.attach(&gtk::Label::builder().label("Mode").xalign(0.0).build(), 0, 2, 1, 1);
    grid.attach(&mode, 1, 2, 1, 1);

    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("Import");
    ok.add_css_class("suggested-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&ok);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&grid);
    content.append(&status);
    content.append(&buttons);
    dialog.set_child(Some(&content));
    dialog.set_default_widget(Some(&ok));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    let window = parent.clone();
    ok.connect_clicked({
        let dialog = dialog.clone();
        move |ok| {
            let secret = SecretString::from(pw.text().to_string());
            let replace = mode.selected() == 1;
            let path = path.clone();
            ok.set_sensitive(false);
            status.set_text("Decrypting…");
            let (dialog, ok, status, pw) = (dialog.clone(), ok.clone(), status.clone(), pw.clone());
            let (state, list, window) = (state.clone(), list.clone(), window.clone());
            glib::spawn_future_local(async move {
                let r = gio::spawn_blocking(move || store::read_backup(&path, &secret)).await;
                ok.set_sensitive(true);
                let data = match r {
                    Ok(Ok(d)) => d,
                    Ok(Err(store::LoadError::WrongPassword)) => {
                        status.set_text("Wrong password for this backup.");
                        pw.set_text("");
                        pw.grab_focus();
                        return;
                    }
                    Ok(Err(store::LoadError::Corrupt)) => {
                        status.set_text("Not a valid SSH Manager backup.");
                        return;
                    }
                    Ok(Err(store::LoadError::Io(e))) => {
                        status.set_text(&format!("Read error: {e}"));
                        return;
                    }
                    Err(_) => {
                        status.set_text("Unexpected error.");
                        return;
                    }
                };
                dialog.close();
                let n_current = state.borrow().servers.len();
                let w = window.clone();
                let apply = move |data: store::Data| {
                    let msg = {
                        let mut st = state.borrow_mut();
                        let st = &mut *st;
                        let msg = if replace {
                            let n = data.servers.len();
                            st.servers = data.servers;
                            st.groups = data.groups;
                            format!("Restored {n} server(s) from the backup.")
                        } else {
                            let (added, dupes) = store::merge(&mut st.servers, &mut st.groups, data);
                            let mut m = format!("Imported {added} server(s).");
                            if dupes > 0 {
                                m.push_str(&format!("\n{dupes} already existed and were skipped."));
                            }
                            m
                        };
                        // Saved under *this* app's master password.
                        save_servers(st);
                        msg
                    };
                    refresh_sidebar(&list, &state, &window);
                    show_message(&window, "Backup Imported", &msg);
                };
                if replace {
                    let n = n_current;
                    let data = RefCell::new(Some(data));
                    confirm_destructive(
                        &w,
                        "Replace All Servers",
                        &format!("This deletes your {n} current server(s) and replaces them with the backup. Continue?"),
                        "Replace",
                        move || {
                            if let Some(d) = data.borrow_mut().take() {
                                apply(d);
                            }
                        },
                    );
                } else {
                    apply(data);
                }
            });
        }
    });
    dialog.present();
}

/// Options -> Import from Ásbrú: pick a `pac_export.yml`, merge its SSH
/// connections into the store (skipping exact duplicates), then report.
fn import_asbru(parent: &ApplicationWindow, state: State, list: gtk::ListBox) {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Ásbrú export (*.yml, *.yaml)"));
    filter.add_pattern("*.yml");
    filter.add_pattern("*.yaml");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    let file_dialog = gtk::FileDialog::builder()
        .title("Import Ásbrú Export")
        .filters(&filters)
        .default_filter(&filter)
        .build();

    let window = parent.clone();
    file_dialog.open(Some(parent), gio::Cancellable::NONE, move |res| {
        let Ok(file) = res else { return }; // cancelled
        let Some(path) = file.path() else { return };
        let msg = match std::fs::read_to_string(&path)
            .map_err(|e| format!("Could not read file: {e}"))
            .and_then(|txt| asbru::parse(&txt))
        {
            Err(e) => format!("Import failed.\n\n{e}"),
            Ok(result) => {
                let (added, dupes) = {
                    let mut st = state.borrow_mut();
                    let st = &mut *st;
                    let incoming = store::Data { servers: result.servers, ..Default::default() };
                    let r = store::merge(&mut st.servers, &mut st.groups, incoming);
                    if r.0 > 0 {
                        save_servers(st);
                    }
                    r
                };
                refresh_sidebar(&list, &state, &window);
                let mut m = format!("Imported {added} server(s).");
                if dupes > 0 {
                    m.push_str(&format!("\n{dupes} already existed and were skipped."));
                }
                if !result.skipped.is_empty() {
                    m.push_str(&format!(
                        "\n{} non-SSH connection(s) skipped:",
                        result.skipped.len()
                    ));
                    for (name, why) in result.skipped.iter().take(15) {
                        m.push_str(&format!("\n  • {name} ({why})"));
                    }
                    if result.skipped.len() > 15 {
                        m.push_str("\n  …");
                    }
                }
                m
            }
        };
        gtk::AlertDialog::builder()
            .modal(true)
            .message("Ásbrú Import")
            .detail(msg)
            .build()
            .show(Some(&window));
    });
}

/// Add (`edit = None`) or edit (`edit = Some(index)`) a server.
fn show_edit_dialog(
    parent: &ApplicationWindow,
    state: State,
    list: gtk::ListBox,
    edit: Option<usize>,
) {
    let existing = edit.and_then(|i| state.borrow().servers.get(i).cloned());
    let dialog = gtk::Window::builder()
        .title(if edit.is_some() { "Edit Server" } else { "Add Server" })
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();

    let pre = |f: fn(&Server) -> &str| existing.as_ref().map(|s| f(s)).unwrap_or("");
    let name = gtk::Entry::builder().placeholder_text("Name").text(pre(|s| &s.name)).build();
    let host = gtk::Entry::builder().placeholder_text("Host").text(pre(|s| &s.host)).build();
    let user = gtk::Entry::builder().placeholder_text("User").text(pre(|s| &s.user)).build();
    let port = gtk::Entry::builder()
        .placeholder_text("22")
        .input_purpose(gtk::InputPurpose::Digits)
        .text(existing.as_ref().filter(|s| s.port != 0).map(|s| s.port.to_string()).unwrap_or_default())
        .build();
    let group = gtk::Entry::builder()
        .placeholder_text("Group (optional) — pick or type a new one")
        .text(pre(|s| &s.group))
        .hexpand(true)
        .build();
    // Dropdown of existing groups next to the entry; typing a new path still works.
    let group_btn = gtk::MenuButton::builder().tooltip_text("Choose an existing group").build();
    {
        let paths = all_group_paths(&state.borrow().servers);
        group_btn.set_sensitive(!paths.is_empty());
        let group_list = gtk::ListBox::new();
        group_list.set_selection_mode(gtk::SelectionMode::None);
        for p in &paths {
            group_list.append(
                &gtk::Label::builder()
                    .label(p).xalign(0.0)
                    .margin_top(4).margin_bottom(4).margin_start(6).margin_end(6)
                    .build(),
            );
        }
        let scroll = gtk::ScrolledWindow::builder()
            .child(&group_list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .max_content_height(320)
            .build();
        let popover = gtk::Popover::new();
        popover.set_child(Some(&scroll));
        group_btn.set_popover(Some(&popover));
        let group = group.clone();
        group_list.connect_row_activated(move |_, row| {
            if let Some(l) = row.child().and_downcast::<gtk::Label>() {
                group.set_text(&l.text());
            }
            popover.popdown();
        });
    }
    let group_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    group_row.append(&group);
    group_row.append(&group_btn);
    let password = gtk::Entry::builder()
        .placeholder_text("Password (blank = key or agent)")
        .text(pre(|s| &s.password))
        .visibility(false).hexpand(true).build();
    // Eye toggle to reveal the password, and a button to copy it.
    let show_pw = gtk::ToggleButton::builder()
        .icon_name("view-reveal-symbolic")
        .tooltip_text("Show password")
        .build();
    {
        let password = password.clone();
        show_pw.connect_toggled(move |b| {
            let on = b.is_active();
            password.set_visibility(on);
            b.set_icon_name(if on { "view-conceal-symbolic" } else { "view-reveal-symbolic" });
            b.set_tooltip_text(Some(if on { "Hide password" } else { "Show password" }));
        });
    }
    let copy_pw = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy password")
        .build();
    {
        let password = password.clone();
        copy_pw.connect_clicked(move |b| {
            let text = password.text();
            if !text.is_empty() {
                b.clipboard().set_text(&text);
                b.set_tooltip_text(Some("Copied"));
            }
        });
    }
    let pw_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    pw_row.append(&password);
    pw_row.append(&show_pw);
    pw_row.append(&copy_pw);

    // Key file picker: an entry + Browse button.
    let keyfile = gtk::Entry::builder()
        .placeholder_text("Private key file (optional)")
        .text(pre(|s| &s.keyfile))
        .hexpand(true).build();
    let browse = gtk::Button::with_label("Browse");
    let key_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    key_row.append(&keyfile);
    key_row.append(&browse);

    {
        let keyfile = keyfile.clone();
        let dialog = dialog.clone();
        browse.connect_clicked(move |_| {
            let file_dialog = gtk::FileDialog::builder().title("Select Private Key").build();
            let keyfile = keyfile.clone();
            file_dialog.open(Some(&dialog), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(path) = file.path() {
                        keyfile.set_text(&path.to_string_lossy());
                    }
                }
            });
        });
    }

    let grid = gtk::Grid::builder()
        .row_spacing(6).column_spacing(6).margin_top(12)
        .margin_bottom(12).margin_start(12).margin_end(12).build();
    let mut r = 0;
    let mut field = |label: &str, w: &gtk::Widget| {
        grid.attach(&gtk::Label::builder().label(label).xalign(0.0).build(), 0, r, 1, 1);
        grid.attach(w, 1, r, 1, 1);
        r += 1;
    };
    field("Name", name.upcast_ref());
    field("Host", host.upcast_ref());
    field("Port", port.upcast_ref());
    field("User", user.upcast_ref());
    field("Group", group_row.upcast_ref());
    field("Password", pw_row.upcast_ref());
    field("Key file", key_row.upcast_ref());

    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("OK");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&ok);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&grid);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    ok.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            let s = Server {
                name: name.text().to_string(),
                host: host.text().to_string(),
                user: user.text().to_string(),
                group: group.text().to_string(),
                password: password.text().to_string(),
                keyfile: keyfile.text().to_string(),
                port: port.text().trim().parse().unwrap_or(0),
                color: existing.as_ref().map(|s| s.color.clone()).unwrap_or_default(),
            };
            if !s.name.is_empty() && !s.host.is_empty() {
                {
                    let mut st = state.borrow_mut();
                    match edit {
                        Some(i) if i < st.servers.len() => st.servers[i] = s,
                        _ => st.servers.push(s),
                    }
                    save_servers(&st);
                }
                refresh_sidebar(&list, &state, &dialog_parent(&dialog));
            }
            dialog.close();
        }
    });

    dialog.present();
}

/// Everything a terminal pane needs to spawn siblings (splits) or close itself.
#[derive(Clone)]
struct PaneCtx {
    server: Rc<Server>,
    color: Option<&'static str>,
    notebook: gtk::Notebook,
    /// The notebook page (tab content) this pane lives in.
    page: gtk::Box,
}

/// Open a new tab: optional color strip on top, one SSH pane below. Panes can
/// then be split (Terminator-style) via right-click or Ctrl+Shift+E / O.
fn open_terminal_tab(notebook: &gtk::Notebook, server: &Server, color: Option<&'static str>) {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if let Some(c) = color {
        let strip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        strip.add_css_class(&format!("strip-{c}"));
        page.append(&strip);
    }
    let ctx = PaneCtx {
        server: Rc::new(server.clone()),
        color,
        notebook: notebook.clone(),
        page: page.clone(),
    };
    let terminal = new_pane(&ctx);
    page.append(&terminal);

    let tab_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    if let Some(dot) = color_dot(color) {
        tab_box.append(&dot);
    }
    let title = gtk::Label::new(Some(&server.name));
    if let Some(c) = color {
        title.add_css_class(&format!("tag-{c}"));
    }
    let close = gtk::Button::from_icon_name("window-close-symbolic");
    close.set_has_frame(false);
    tab_box.append(&title);
    tab_box.append(&close);

    notebook.append_page(&page, Some(&tab_box));
    notebook.set_tab_reorderable(&page, true);
    notebook.set_current_page(notebook.page_num(&page));
    terminal.grab_focus();

    {
        let notebook = notebook.clone();
        let page = page.clone();
        let name = server.name.clone();
        close.connect_clicked(move |_| {
            let close_page = {
                let notebook = notebook.clone();
                let page = page.clone();
                move || {
                    if let Some(n) = notebook.page_num(&page) {
                        notebook.remove_page(Some(n));
                    }
                }
            };
            // Only prompt while an SSH session in this tab is live.
            if tab_is_connected(page.upcast_ref()) {
                if let Some(window) = notebook.root().and_downcast::<gtk::Window>() {
                    confirm_close_tab(&window, &name, close_page);
                    return;
                }
            }
            close_page();
        });
    }
}

/// Dark terminal theme (Tango palette). The background is tinted slightly
/// toward the server's color so production boxes are recognizable at a glance.
const TERM_BG: &str = "#1e1e1e";
const TERM_FG: &str = "#d4d4d4";
const TERM_PALETTE: [&str; 16] = [
    "#2e3436", "#cc0000", "#4e9a06", "#c4a000", "#3465a4", "#75507b", "#06989a", "#d3d7cf",
    "#555753", "#ef2929", "#8ae234", "#fce94f", "#729fcf", "#ad7fa8", "#34e2e2", "#eeeeec",
];

/// Blend hex color `b` into `a` by `t` (0..1), returning "#rrggbb".
fn mix(a: &str, b: &str, t: f64) -> String {
    let rgb = |h: &str| {
        let h = h.trim_start_matches('#');
        let c = |i: usize| u8::from_str_radix(h.get(i..i + 2).unwrap_or("00"), 16).unwrap_or(0) as f64;
        [c(0), c(2), c(4)]
    };
    let (x, y) = (rgb(a), rgb(b));
    let ch = |i: usize| (x[i] + (y[i] - x[i]) * t).round().clamp(0.0, 255.0) as u8;
    format!("#{:02x}{:02x}{:02x}", ch(0), ch(1), ch(2))
}

fn apply_terminal_theme(terminal: &Terminal, color: Option<&str>) {
    let rgba = |h: &str| gtk::gdk::RGBA::parse(h).unwrap_or(gtk::gdk::RGBA::BLACK);
    let bg = match color.and_then(color_hex) {
        Some(hex) => mix(TERM_BG, hex, 0.12),
        None => TERM_BG.to_string(),
    };
    let palette: Vec<gtk::gdk::RGBA> = TERM_PALETTE.iter().map(|h| rgba(h)).collect();
    let refs: Vec<&gtk::gdk::RGBA> = palette.iter().collect();
    terminal.set_colors(Some(&rgba(TERM_FG)), Some(&rgba(&bg)), &refs);
    terminal.set_bold_is_bright(true);
}

/// Create a terminal pane running SSH to `ctx.server`.
fn new_pane(ctx: &PaneCtx) -> Terminal {
    let terminal = Terminal::new();
    terminal.set_hexpand(true);
    terminal.set_vexpand(true);
    terminal.set_scrollback_lines(10_000);
    apply_terminal_theme(&terminal, ctx.color);

    // Actions shared by the keyboard shortcuts and the right-click menu.
    let actions = gio::SimpleActionGroup::new();
    let add = |name: &str, f: Box<dyn Fn()>| {
        let a = gio::SimpleAction::new(name, None);
        a.connect_activate(move |_, _| f());
        actions.add_action(&a);
        a
    };
    let copy = add("copy", Box::new({
        let t = terminal.clone();
        move || t.copy_clipboard_format(vte4::Format::Text)
    }));
    let paste = add("paste", Box::new({
        let t = terminal.clone();
        move || t.paste_clipboard()
    }));
    let split_h = add("split-h", Box::new({
        let (ctx, t) = (ctx.clone(), terminal.downgrade());
        move || if let Some(t) = t.upgrade() { split_pane(&ctx, &t, gtk::Orientation::Horizontal) }
    }));
    let split_v = add("split-v", Box::new({
        let (ctx, t) = (ctx.clone(), terminal.downgrade());
        move || if let Some(t) = t.upgrade() { split_pane(&ctx, &t, gtk::Orientation::Vertical) }
    }));
    let close = add("close", Box::new({
        let (ctx, t) = (ctx.clone(), terminal.downgrade());
        move || if let Some(t) = t.upgrade() { close_pane(&ctx, &t) }
    }));
    let reconnect_action = add("reconnect", Box::new({
        let (server, t) = (ctx.server.clone(), terminal.downgrade());
        move || if let Some(t) = t.upgrade() { reconnect(&t, &server) }
    }));
    terminal.insert_action_group("term", Some(&actions));

    // Ctrl+Shift+C/V copy/paste; Ctrl+Shift+E/O split; Ctrl+Shift+W close pane;
    // Ctrl+Shift+R reconnect. Once the session has ended, Enter reconnects and
    // Esc cancels a pending automatic reconnect.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = terminal.downgrade();
    keys.connect_key_pressed(move |_, key, _, mods| {
        use gtk::gdk::{Key, ModifierType};
        if let Some(t) = weak.upgrade().filter(|t| !is_connected(t)) {
            match key {
                Key::Return | Key::KP_Enter => {
                    reconnect_action.activate(None);
                    return glib::Propagation::Stop;
                }
                Key::Escape => {
                    if unsafe { t.data::<glib::SourceId>("auto-reconnect") }.is_some() {
                        cancel_auto_reconnect(&t);
                        t.feed(format!("\x1b[1;33mAuto-reconnect cancelled.\x1b[0m {RECONNECT_HINT}").as_bytes());
                    }
                    return glib::Propagation::Stop;
                }
                _ => {}
            }
        }
        if !mods.contains(ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK) {
            return glib::Propagation::Proceed;
        }
        let action = match key {
            Key::C | Key::c => &copy,
            Key::V | Key::v => &paste,
            Key::E | Key::e => &split_h,
            Key::O | Key::o => &split_v,
            Key::W | Key::w => &close,
            Key::R | Key::r => &reconnect_action,
            _ => return glib::Propagation::Proceed,
        };
        action.activate(None);
        glib::Propagation::Stop
    });
    terminal.add_controller(keys);

    let model = gio::Menu::new();
    let item = |label: &str, action: &str, accel: &str| {
        let i = gio::MenuItem::new(Some(label), Some(action));
        i.set_attribute_value("accel", Some(&accel.to_variant()));
        i
    };
    let clip = gio::Menu::new();
    clip.append_item(&item("Copy", "term.copy", "<Ctrl><Shift>c"));
    clip.append_item(&item("Paste", "term.paste", "<Ctrl><Shift>v"));
    let split = gio::Menu::new();
    split.append_item(&item("Split Side by Side", "term.split-h", "<Ctrl><Shift>e"));
    split.append_item(&item("Split Top / Bottom", "term.split-v", "<Ctrl><Shift>o"));
    split.append_item(&item("Close Pane", "term.close", "<Ctrl><Shift>w"));
    let session = gio::Menu::new();
    session.append_item(&item("Reconnect", "term.reconnect", "<Ctrl><Shift>r"));
    model.append_section(None, &clip);
    model.append_section(None, &split);
    model.append_section(None, &session);

    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
    let weak = terminal.downgrade();
    gesture.connect_pressed(move |_, _, x, y| {
        let Some(t) = weak.upgrade() else { return };
        let popover = gtk::PopoverMenu::from_model(Some(&model));
        popover.set_has_arrow(false);
        popover.set_parent(&t);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        popover.popup();
    });
    terminal.add_controller(gesture);

    watch_session(&terminal, ctx.server.clone());
    spawn_ssh(&terminal, &ctx.server);
    terminal
}

/// Put `new` where `old` sits (in a Paned slot or the page box).
fn replace_widget(old: &gtk::Widget, new: &gtk::Widget) {
    let Some(parent) = old.parent() else { return };
    if let Some(p) = parent.downcast_ref::<gtk::Paned>() {
        if p.start_child().as_ref() == Some(old) {
            p.set_start_child(Some(new));
        } else {
            p.set_end_child(Some(new));
        }
    } else if let Some(b) = parent.downcast_ref::<gtk::Box>() {
        b.insert_child_after(new, Some(old));
        b.remove(old);
    }
}

/// Split `term` in two; the new half opens another session to the same server.
fn split_pane(ctx: &PaneCtx, term: &Terminal, orientation: gtk::Orientation) {
    let new = new_pane(ctx);
    let paned = gtk::Paned::builder()
        .orientation(orientation)
        .wide_handle(true)
        .resize_start_child(true)
        .resize_end_child(true)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .build();
    let size = if orientation == gtk::Orientation::Horizontal { term.width() } else { term.height() };
    replace_widget(term.upcast_ref(), paned.upcast_ref());
    paned.set_start_child(Some(term));
    paned.set_end_child(Some(&new));
    if size > 0 {
        paned.set_position(size / 2);
    }
    new.grab_focus();
}

/// Close one pane (its sibling takes the space); closing the last pane closes the tab.
fn close_pane(ctx: &PaneCtx, term: &Terminal) {
    let do_close = {
        let ctx = ctx.clone();
        let term = term.clone();
        move || {
            match term.parent().and_downcast::<gtk::Paned>() {
                Some(p) => {
                    let sibling = if p.start_child().as_ref() == Some(term.upcast_ref()) {
                        p.end_child()
                    } else {
                        p.start_child()
                    };
                    p.set_start_child(None::<&gtk::Widget>);
                    p.set_end_child(None::<&gtk::Widget>);
                    if let Some(sib) = sibling {
                        replace_widget(p.upcast_ref(), &sib);
                        if let Some(t) = terminals_in(&sib).first() {
                            t.grab_focus();
                        }
                    }
                }
                None => {
                    if let Some(n) = ctx.notebook.page_num(&ctx.page) {
                        ctx.notebook.remove_page(Some(n));
                    }
                }
            }
        }
    };
    if is_connected(term) {
        if let Some(window) = ctx.notebook.root().and_downcast::<gtk::Window>() {
            confirm_close_tab(&window, &ctx.server.name, do_close);
            return;
        }
    }
    do_close();
}

/// Start `ssh` (via sshpass for password auth) in `terminal`.
fn spawn_ssh(terminal: &Terminal, server: &Server) {
    // No user -> let ssh pick it (ssh config / local username).
    let target = if server.user.trim().is_empty() {
        server.host.clone()
    } else {
        format!("{}@{}", server.user.trim(), server.host)
    };

    // Build argv:
    //  - key file  -> ssh -i <key> user@host
    //  - password  -> sshpass -e ssh user@host   (password via SSHPASS env)
    //  - neither   -> ssh user@host              (agent / default keys)
    let mut argv: Vec<String> = Vec::new();
    // Advertise color support; ssh forwards TERM and the remote picks it up.
    let mut env: Vec<String> = vec!["TERM=xterm-256color".into(), "COLORTERM=truecolor".into()];
    if !server.password.is_empty() {
        argv.push("sshpass".into());
        argv.push("-e".into());
        env.push(format!("SSHPASS={}", server.password));
    }
    argv.push("ssh".into());
    if !server.keyfile.trim().is_empty() {
        argv.push("-i".into());
        argv.push(server.keyfile.trim().to_string());
    }
    if server.port != 0 && server.port != 22 {
        argv.push("-p".into());
        argv.push(server.port.to_string());
    }
    argv.push(target);

    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env_refs: Vec<&str> = env.iter().map(String::as_str).collect();
    unsafe { terminal.set_data("started", std::time::Instant::now()) };
    terminal.spawn_async(
        PtyFlags::DEFAULT,
        None,
        &argv_refs,
        &env_refs,
        glib::SpawnFlags::DEFAULT,
        || {},
        -1,
        None::<&gio::Cancellable>,
        {
            // Mark connected once the child spawns; cleared on exit (see watch_session).
            let terminal = terminal.clone();
            move |res| match res {
                Ok(_) => unsafe { terminal.set_data("connected", true) },
                Err(e) => terminal.feed(
                    format!("\r\n\x1b[1;31mCould not start ssh: {e}\x1b[0m\r\n{RECONNECT_HINT}").as_bytes(),
                ),
            }
        },
    );
}

const RECONNECT_HINT: &str = "\x1b[1;33mPress Enter to reconnect\x1b[0m (Ctrl+Shift+W closes the pane)\r\n";
/// ssh exits with 255 when the connection itself fails or drops.
const SSH_CONN_ERROR: i32 = 255;
/// sshpass refuses to answer ssh's host-key prompts and exits with these codes.
const SSHPASS_UNKNOWN_HOST: i32 = 6;
const SSHPASS_KEY_CHANGED: i32 = 7;
const AUTO_RECONNECT_TRIES: u32 = 5;
const AUTO_RECONNECT_DELAY_SECS: u32 = 3;

/// Turn a raw wait status into an exit code (None if killed by a signal).
fn exit_code(status: i32) -> Option<i32> {
    (status & 0x7f == 0).then_some((status >> 8) & 0xff)
}

fn cancel_auto_reconnect(t: &Terminal) {
    if let Some(id) = unsafe { t.steal_data::<glib::SourceId>("auto-reconnect") } {
        id.remove();
    }
}

/// Reconnect `t` now (drops any pending automatic retry).
fn reconnect(t: &Terminal, server: &Server) {
    cancel_auto_reconnect(t);
    if is_connected(t) {
        return;
    }
    t.feed(b"\r\n\x1b[1;36mReconnecting...\x1b[0m\r\n");
    spawn_ssh(t, server);
}

/// When the session ends, say so in the pane and offer to reconnect. A dropped
/// connection (ssh exit 255) retries automatically a few times.
fn watch_session(terminal: &Terminal, server: Rc<Server>) {
    terminal.connect_child_exited(move |t, status| {
        unsafe { t.set_data("connected", false) };
        let lived = unsafe { t.data::<std::time::Instant>("started").map(|p| p.as_ref().elapsed()) }
            .unwrap_or_default();
        let mut tries = unsafe { t.steal_data::<u32>("auto-tries") }.unwrap_or(0);
        if lived.as_secs() >= 15 {
            tries = 0; // it was a working session, start counting afresh
        }

        let code = exit_code(status);
        if code == Some(SSHPASS_UNKNOWN_HOST) && !server.password.is_empty() {
            offer_host_key(t, &server, false);
            return;
        }
        // A changed host key makes ssh exit 255 like any drop; spot it in the
        // output so we offer the replace-key dialog instead of auto-retrying.
        let recent = recent_text(t);
        let key_changed = recent.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
            || (code == Some(SSHPASS_KEY_CHANGED) && !server.password.is_empty());
        if key_changed {
            offer_host_key(t, &server, true);
            return;
        }
        let key_failed = recent.contains("Host key verification failed");
        let dropped = code == Some(SSH_CONN_ERROR) && !key_failed;
        let what = match code {
            Some(SSH_CONN_ERROR) if key_failed => "Host key verification failed".to_string(),
            Some(SSH_CONN_ERROR) => "Connection lost".to_string(),
            Some(0) => "Session closed".to_string(),
            Some(c) => format!("Session ended (exit code {c})"),
            None => "Session terminated".to_string(),
        };
        t.feed(format!("\r\n\x1b[1;31m── {what} ──\x1b[0m\r\n").as_bytes());

        if dropped && tries < AUTO_RECONNECT_TRIES {
            tries += 1;
            unsafe { t.set_data("auto-tries", tries) };
            t.feed(
                format!(
                    "\x1b[1;33mReconnecting in {AUTO_RECONNECT_DELAY_SECS}s (attempt {tries}/{AUTO_RECONNECT_TRIES})\x1b[0m \
                     - Enter: now, Esc: cancel\r\n"
                )
                .as_bytes(),
            );
            let weak = t.downgrade();
            let server = server.clone();
            let id = glib::timeout_add_seconds_local_once(AUTO_RECONNECT_DELAY_SECS, move || {
                if let Some(t) = weak.upgrade() {
                    // The source is firing; forget it so it isn't removed twice.
                    let _ = unsafe { t.steal_data::<glib::SourceId>("auto-reconnect") };
                    if !is_connected(&t) {
                        t.feed(b"\x1b[1;36mReconnecting...\x1b[0m\r\n");
                        spawn_ssh(&t, &server);
                    }
                }
            });
            unsafe { t.set_data("auto-reconnect", id) };
        } else {
            if dropped {
                t.feed(b"\x1b[1;31mGave up reconnecting automatically.\x1b[0m\r\n");
            }
            t.feed(RECONNECT_HINT.as_bytes());
        }
    });
}

/// sshpass exits (code 6) on an unknown host key instead of showing ssh's
/// yes/no prompt, and a changed key fails with a generic exit 255. Fetch the
/// key, let the user verify its fingerprint in a dialog, then store it in
/// known_hosts (replacing the old one if changed) and reconnect.
fn offer_host_key(t: &Terminal, server: &Server, changed: bool) {
    t.feed(if changed {
        b"\x1b[1;31mHost key CHANGED - fetching the new fingerprint...\x1b[0m\r\n"
    } else {
        b"\x1b[1;36mUnknown host key - fetching fingerprint...\x1b[0m\r\n"
    });
    let port = if server.port == 0 { 22 } else { server.port }.to_string();
    let argv: Vec<&std::ffi::OsStr> = ["ssh-keyscan", "-T", "5", "-p", &port, &server.host]
        .into_iter().map(std::ffi::OsStr::new).collect();
    let scan = match gio::Subprocess::newv(
        &argv,
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    ) {
        Ok(p) => p,
        Err(e) => return host_key_failed(t, &format!("Could not run ssh-keyscan: {e}")),
    };
    // -T only bounds the connect phase; keyscan can stall forever waiting for
    // a banner, so enforce an overall deadline.
    let cancellable = gio::Cancellable::new();
    glib::timeout_add_seconds_local_once(15, {
        let (cancellable, scan) = (cancellable.clone(), scan.clone());
        move || {
            cancellable.cancel();
            scan.force_exit();
        }
    });
    scan.communicate_async(None, Some(&cancellable), {
        let (t, server) = (t.clone(), server.clone());
        move |res| {
            let out = match res {
                Ok((Some(out), _)) => out,
                Ok(_) => return host_key_failed(&t, "ssh-keyscan returned no output"),
                Err(e) => {
                    let msg = if e.matches(gio::IOErrorEnum::Cancelled) {
                        format!("Timed out fetching the host key from {}:{}", server.host, port)
                    } else {
                        format!("ssh-keyscan failed: {e}")
                    };
                    return host_key_failed(&t, &msg);
                }
            };
            let keys = String::from_utf8_lossy(&out)
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                .collect::<Vec<_>>()
                .join("\n");
            if keys.is_empty() {
                return host_key_failed(&t, &format!("No host key received from {}:{port}", server.host));
            }
            // STDIN_PIPE is required or communicate_async refuses the input
            // and ssh-keygen blocks forever reading /dev/stdin.
            let fp = match gio::Subprocess::newv(
                ["ssh-keygen", "-l", "-f", "/dev/stdin"]
                    .iter().map(|s| std::ffi::OsStr::new(s)).collect::<Vec<_>>().as_slice(),
                gio::SubprocessFlags::STDIN_PIPE
                    | gio::SubprocessFlags::STDOUT_PIPE
                    | gio::SubprocessFlags::STDERR_PIPE,
            ) {
                Ok(p) => p,
                Err(e) => return host_key_failed(&t, &format!("Could not run ssh-keygen: {e}")),
            };
            fp.communicate_async(Some(&glib::Bytes::from(keys.as_bytes())), None::<&gio::Cancellable>, {
                let (t, server, keys) = (t.clone(), server.clone(), keys);
                move |res| match res {
                    Ok((Some(fps), _)) => {
                        confirm_host_key(&t, &server, &keys, String::from_utf8_lossy(&fps).trim(), changed)
                    }
                    Ok(_) => host_key_failed(&t, "ssh-keygen returned no output"),
                    Err(e) => host_key_failed(&t, &format!("ssh-keygen failed: {e}")),
                }
            });
        }
    });
}

fn host_key_failed(t: &Terminal, msg: &str) {
    t.feed(format!("\x1b[1;31m{msg}\x1b[0m\r\n{RECONNECT_HINT}").as_bytes());
}

/// Modal dialog showing the host key fingerprints; accepting saves the key
/// to known_hosts (replacing the old one if changed) and reconnects.
fn confirm_host_key(t: &Terminal, server: &Server, keys: &str, fingerprints: &str, changed: bool) {
    let Some(window) = t.root().and_downcast::<gtk::Window>() else {
        return host_key_failed(t, "No window available to show the host key dialog");
    };
    let dialog = gtk::Window::builder()
        .title(if changed { "Host Key Changed" } else { "Unknown Host Key" })
        .transient_for(&window)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let message = if changed {
        format!(
            "The host key for \"{}\" ({}) has CHANGED.\nThis happens after a server reinstall, but it can also mean someone is \
             intercepting the connection (MITM attack). Only accept if you expected the change.",
            server.name, server.host
        )
    } else {
        format!(
            "First connection to \"{}\" ({}).\nVerify the host key fingerprint, then accept to save it and connect.",
            server.name, server.host
        )
    };
    let label = gtk::Label::builder()
        .label(message)
        .wrap(true)
        .max_width_chars(60)
        .margin_top(16).margin_bottom(8).margin_start(16).margin_end(16)
        .build();
    let fp = gtk::Label::builder()
        .label(fingerprints)
        .selectable(true)
        .css_classes(["monospace"])
        .margin_bottom(12).margin_start(16).margin_end(16)
        .build();
    let cancel = gtk::Button::with_label("Cancel");
    let accept = gtk::Button::with_label(if changed { "Replace Key & Connect" } else { "Accept & Connect" });
    accept.add_css_class(if changed { "destructive-action" } else { "suggested-action" });
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&accept);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&label);
    content.append(&fp);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    let accepted = Rc::new(std::cell::Cell::new(false));
    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    accept.connect_clicked({
        let (dialog, t, server, keys, accepted) =
            (dialog.clone(), t.clone(), server.clone(), keys.to_string(), accepted.clone());
        move |_| {
            accepted.set(true);
            if changed {
                remove_known_host(&server);
            }
            match append_known_hosts(&keys) {
                Ok(()) => reconnect(&t, &server),
                Err(e) => host_key_failed(&t, &format!("Could not write known_hosts: {e}")),
            }
            dialog.close();
        }
    });
    dialog.connect_close_request({
        let (t, accepted) = (t.clone(), accepted.clone());
        move |_| {
            if !accepted.get() {
                t.feed(RECONNECT_HINT.as_bytes());
            }
            glib::Propagation::Proceed
        }
    });
    if changed { cancel.grab_focus(); } else { accept.grab_focus(); }
    dialog.present();
}

/// The last screenful of terminal text, to spot ssh's host-key errors.
fn recent_text(t: &Terminal) -> String {
    let rows = t.row_count();
    t.text_range_format(vte4::Format::Text, rows - 80, 0, rows, t.column_count())
        .0
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Drop the old known_hosts entries for this host (all key types).
fn remove_known_host(server: &Server) {
    let kh_host = if server.port == 0 || server.port == 22 {
        server.host.clone()
    } else {
        format!("[{}]:{}", server.host, server.port)
    };
    let _ = std::process::Command::new("ssh-keygen").arg("-R").arg(kh_host).output();
}

fn append_known_hosts(keys: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let ssh_dir = dirs::home_dir()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no home directory"))?
        .join(".ssh");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&ssh_dir)?;
    let mut f = std::fs::OpenOptions::new()
        .append(true).create(true).mode(0o600)
        .open(ssh_dir.join("known_hosts"))?;
    f.write_all(format!("{keys}\n").as_bytes())
}

fn is_connected(t: &Terminal) -> bool {
    unsafe { t.data::<bool>("connected").map(|p| *p.as_ref()).unwrap_or(false) }
}

/// All terminal panes inside `w` (a tab page, a Paned, or a terminal itself).
fn terminals_in(w: &gtk::Widget) -> Vec<Terminal> {
    if let Some(t) = w.downcast_ref::<Terminal>() {
        return vec![t.clone()];
    }
    let mut out = Vec::new();
    let mut child = w.first_child();
    while let Some(c) = child {
        out.extend(terminals_in(&c));
        child = c.next_sibling();
    }
    out
}

/// True if any SSH session in this tab page is still running.
fn tab_is_connected(page: &gtk::Widget) -> bool {
    terminals_in(page).iter().any(is_connected)
}

/// Confirm closing a tab whose SSH session is still connected.
fn confirm_close_tab(window: &gtk::Window, name: &str, on_confirm: impl Fn() + 'static) {
    let dialog = gtk::Window::builder()
        .title("Close Connection")
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let label = gtk::Label::builder()
        .label(format!("\"{name}\" is still connected. Close this tab?"))
        .margin_top(16).margin_bottom(8).margin_start(16).margin_end(16)
        .build();
    let cancel = gtk::Button::with_label("Cancel");
    let confirm = gtk::Button::with_label("Close");
    confirm.add_css_class("destructive-action");
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6).halign(gtk::Align::End)
        .margin_bottom(12).margin_end(12).build();
    buttons.append(&cancel);
    buttons.append(&confirm);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&label);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| dialog.close()
    });
    confirm.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            on_confirm();
            dialog.close();
        }
    });
    dialog.present();
}
