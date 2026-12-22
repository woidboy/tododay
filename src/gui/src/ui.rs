use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use adw::{self, Application};
use anyhow::{anyhow, Result};
use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime};
use glib::{clone, BoxedAnyObject};
use gtk::gdk;
use gtk::gio;
use gtk::AlertDialog;
use gtk::gio::prelude::*;
use gtk::glib;
use gtk::pango;
use gtk::prelude::*;

use std::collections::{HashMap, HashSet, VecDeque};
use tododay_core::colors;
use tododay_core::feedback;
use tododay_core::parser::parse_line;
use tododay_core::util::{canonical_casing_map, canonicalize_token};
use tododay_core::{data, TodoItem, SortMode, sort_items, t, tc, Preferences, load_preferences, write_preferences};
use tododay_core::{DueRange, SearchMatch, SearchQuery, TodoFilter, NO_TAG};

#[derive(Clone)]
#[derive(PartialEq)]
enum ListEntry {
    Header(String),
    Item(TodoItem),
    /// Kandidat im "Mein Tag"-Planungs-Picker (noch nicht für heute geplant).
    PickerItem(TodoItem),
}

/// Was `AppState::apply_entries` am Store getan hat.
#[derive(Clone, Copy, PartialEq)]
enum ListUpdate {
    Unchanged,
    /// Nur geänderte Abschnitte ersetzt; die übrigen Zeilen bleiben.
    /// `refocus_y`: Der Fokus lag in der Liste und wurde vorher abgenommen;
    /// er gehört danach der Zeile an dieser y-Position.
    Partial { refocus_y: Option<f32> },
    /// Alles ersetzt.
    Full,
}

/// Datenschlüssel am Zeilen-Stack für das gebundene `BoxedAnyObject`.
const ROW_ENTRY_KEY: &str = "row-entry";

/// Zustand außerhalb der `ListEntry`, den das Binden einer Zeile ausliest.
/// `apply_entries` vergleicht ihn mit dem letzten Aufbau, um zu wissen,
/// welche Zeilen trotz gleichem Eintrag neu gebunden werden müssen.
#[derive(Clone, PartialEq)]
struct RowContext {
    highlight: Option<String>,
    selection_mode: bool,
    selected: HashSet<String>,
    compact: bool,
    myday: bool,
    project_colors: Vec<(String, String)>,
}

/// Ein Auftrag der Hintergrund-Schreibwarteschlange (siehe `AppState::submit`).
#[derive(Clone)]
enum WriteJob {
    /// `id` ist der Journal-Eintrag; fehlt nur, wenn das Journal nicht
    /// geschrieben werden konnte.
    Op {
        id: Option<u64>,
        op: data::PendingOp,
        mode: data::ApplyMode,
    },
    Undo,
    /// „Überschreiben" nach einem Konflikt: genau diesen Inhalt schreiben.
    Overwrite(String),
}

enum WriteResult {
    Op(Result<Option<String>>),
    Undo(Result<Option<String>>),
    Overwrite(Result<()>),
}

impl WriteJob {
    /// Läuft im Hintergrund-Thread.
    fn run(&self) -> WriteResult {
        match self {
            WriteJob::Op { op, mode, .. } => WriteResult::Op(op.apply(*mode)),
            WriteJob::Undo => WriteResult::Undo(data::undo()),
            WriteJob::Overwrite(content) => {
                WriteResult::Overwrite(data::force_write_content(content.clone()))
            }
        }
    }

    fn failed(&self, err: anyhow::Error) -> WriteResult {
        match self {
            WriteJob::Op { .. } => WriteResult::Op(Err(err)),
            WriteJob::Undo => WriteResult::Undo(Err(err)),
            WriteJob::Overwrite(_) => WriteResult::Overwrite(Err(err)),
        }
    }
}

thread_local! {
    /// Ein Journal pro Prozess. Öffnet man direkt nach dem Schließen wieder
    /// ein Fenster, während das alte noch speichert, landet es im selben
    /// Prozess (GApplication ist einzelinstanzig) — beide teilen sich dann die
    /// Datei, statt sich gegenseitig ihre Einträge zu überschreiben.
    static JOURNAL: Rc<RefCell<data::Journal>> = Rc::new(RefCell::new(data::Journal::open({
        let mut path = glib::user_data_dir();
        path.push("tododay");
        path.push("pending-writes.json");
        path
    })));
    /// Übrig gebliebene Einträge nur einmal pro Prozess nachholen.
    static JOURNAL_REPLAYED: Cell<bool> = const { Cell::new(false) };
}

/// Eine noch nicht gespeicherte Änderung auf die angezeigte Liste anwenden.
///
/// Das ist eine Vorschau, keine zweite Implementierung: sobald alles
/// gespeichert ist, ersetzt der echte Dateistand sie (samt Details wie der
/// nächsten Instanz einer wiederkehrenden Aufgabe).
fn apply_optimistic(items: &mut Vec<TodoItem>, op: &data::PendingOp) {
    use data::PendingOp as Op;
    fn hits(item: &TodoItem, keys: &[data::TodoKey]) -> bool {
        keys.iter().any(|key| match key.marker.as_deref() {
            Some(marker) if !marker.is_empty() => item.key.marker.as_deref() == Some(marker),
            _ => item.key.line_index == key.line_index,
        })
    }
    fn add_missing(tags: &mut Vec<String>, new: &[String]) {
        for tag in new {
            let tag = tag.trim_start_matches(['+', '@']).trim();
            if !tag.is_empty() && !tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                tags.push(tag.to_string());
            }
        }
    }
    match op {
        Op::SetDone { keys, done } => items
            .iter_mut()
            .filter(|item| hits(item, keys))
            .for_each(|item| item.done = *done),
        Op::SetDue { keys, target } => items
            .iter_mut()
            .filter(|item| hits(item, keys))
            .for_each(|item| {
                let due = data::due_for_target(*target, item.due);
                if data::leaves_myday(due) {
                    item.myday = None;
                }
                item.due = Some(due);
            }),
        Op::SetMyday { key, on } => {
            let today = Local::now().date_naive();
            items
                .iter_mut()
                .filter(|item| hits(item, std::slice::from_ref(key)))
                .for_each(|item| item.myday = on.then_some(today));
        }
        Op::Update { item: updated } => {
            for item in items.iter_mut().filter(|item| hits(item, std::slice::from_ref(&updated.key))) {
                let line_index = item.key.line_index;
                *item = updated.clone();
                item.key.line_index = line_index;
            }
        }
        Op::Delete { keys } => items.retain(|item| !hits(item, keys)),
        Op::Add { line, marker } => {
            let exists = items.iter().any(|i| i.key.marker.as_deref() == Some(marker.as_str()));
            if !exists && let Some(item) = parse_line(line, usize::MAX) {
                items.push(item);
            }
        }
        Op::Assign {
            keys,
            projects,
            contexts,
        } => {
            for item in items.iter_mut().filter(|item| hits(item, keys)) {
                add_missing(&mut item.projects, projects);
                add_missing(&mut item.contexts, contexts);
            }
        }
    }
}

const DEFAULT_DUE_TIME: NaiveTime = NaiveTime::from_hms_opt(0, 0, 0).expect("midnight available");

/// Create (if missing) and return the fallback todos file inside XDG data home.
/// Returns None if the directory cannot be prepared or the file cannot be created.
fn ensure_default_database() -> Option<PathBuf> {
    let mut path = glib::user_data_dir();
    path.push("tododay");
    if let Err(err) = fs::create_dir_all(&path) {
        eprintln!("failed to create data dir {}: {}", path.display(), err);
        return None;
    }
    path.push("todos.md");
    if !path.exists()
        && let Err(err) = fs::write(&path, "") {
            eprintln!("failed to create default todos file {}: {}", path.display(), err);
            return None;
        }
    Some(path)
}

/// Accessible-Label setzen, damit Orca Icon-only-Buttons und Checkboxen
/// vorlesen kann (Tooltips allein sind für Screenreader nicht verlässlich).
fn set_a11y_label(widget: &impl IsA<gtk::Accessible>, label: &str) {
    widget.update_property(&[gtk::accessible::Property::Label(label)]);
}

/// The app's AppStream metadata, embedded so the About dialog shows the same
/// release notes as software centers.
const METAINFO: &str = include_str!("../../../data/io.github.woidboy.Tododay.metainfo.xml");

/// Version and description markup (`<p>`, `<ul>`, `<li>`) of the newest
/// `<release>` in an AppStream metainfo file.
fn latest_release_notes(metainfo: &str) -> Option<(String, String)> {
    let start = metainfo.find("<release ")?;
    let release = &metainfo[start..];
    let tag_end = release.find('>')?;
    let version = release[..tag_end]
        .split("version=\"")
        .nth(1)?
        .split('"')
        .next()?
        .to_string();
    let body_start = release.find("<description>")? + "<description>".len();
    let body_len = release[body_start..].find("</description>")?;
    let notes = release[body_start..body_start + body_len].trim().to_string();
    Some((version, notes))
}

/// GNOME About window, opened from the main menu ("About Tododay").
fn show_about_dialog(parent: &adw::ApplicationWindow) {
    let dialog = adw::AboutDialog::builder()
        .application_icon("io.github.woidboy.Tododay")
        .application_name("Tododay")
        .version(env!("CARGO_PKG_VERSION"))
        .comments(t("Plan your day from a plain Markdown to-do list"))
        .developer_name("woidboy")
        .developers(["woidboy https://github.com/woidboy"])
        .website("https://github.com/woidboy/tododay")
        .issue_url(feedback::github_url(&feedback_system_info()))
        .license_type(gtk::License::Gpl30)
        .copyright("© 2026 woidboy")
        .debug_info(feedback_system_info())
        .debug_info_filename("tododay-debug-info.txt")
        .build();
    if let Some((version, notes)) = latest_release_notes(METAINFO) {
        dialog.set_release_notes_version(&version);
        dialog.set_release_notes(&notes);
    }
    dialog.add_credit_section(
        Some(&t("Based on")),
        &["Reinschrift by Daniel Dumke https://github.com/danst0/ReinschriftTodo"],
    );
    dialog.add_acknowledgement_section(
        Some(&t("Developed with the help of")),
        &["Claude, an AI assistant by Anthropic https://claude.ai"],
    );
    dialog.present(Some(parent));
}

fn launch_uri(uri: &str) {
    gtk::UriLauncher::new(uri).launch(gtk::Window::NONE, gio::Cancellable::NONE, |_| {});
}

/// Systemangaben für den Feedback-Text, ergänzt um GTK und libadwaita.
fn feedback_system_info() -> String {
    feedback::system_info(
        "Desktop",
        &[
            ("GTK", format!("{}.{}.{}", gtk::major_version(), gtk::minor_version(), gtk::micro_version())),
            ("libadwaita", format!("{}.{}.{}", adw::major_version(), adw::minor_version(), adw::micro_version())),
        ],
    )
}

/// Übersetzte Strings für das Einbetten in Builder-UI-XML escapen.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn schedule_poll(state: Rc<AppState>, interval: u32) {
    let weak = Rc::downgrade(&state);
    glib::timeout_add_seconds_local_once(interval, move || {
        let Some(state) = weak.upgrade() else {
            return;
        };
        // Die Abfrage läuft im Hintergrund: ein langsamer oder hängender
        // Server lässt so nicht mehr alle zehn Sekunden das Fenster stocken.
        glib::spawn_future_local(async move {
            let next_interval = match state.check_for_updates().await {
                Ok(_) => 10,
                Err(e) => {
                    eprintln!("{}", t("Auto-reload failed: {}").replace("{}", &e.to_string()));
                    std::cmp::min(interval * 2, 300)
                }
            };
            schedule_poll(state, next_interval);
        });
    });
}

/// Creates an Entry with a dropdown button for suggestions.
/// Returns (entry, horizontal_box) where horizontal_box contains entry + button.
fn create_suggestion_entry(
    initial_text: &str,
    suggestions: &[String],
    prefix: &str,
) -> (gtk::Entry, gtk::Box) {
    let entry = gtk::Entry::new();
    entry.set_text(initial_text);
    entry.set_activates_default(true);
    entry.set_hexpand(true);

    let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    hbox.append(&entry);

    // Only show button if there are suggestions
    if !suggestions.is_empty() {
        let popover = gtk::Popover::new();
        let listbox = gtk::ListBox::new();
        listbox.set_selection_mode(gtk::SelectionMode::None);

        // Take top 5 suggestions
        for suggestion in suggestions.iter().take(5) {
            let label_text = format!("{}{}", prefix, suggestion);
            let label = gtk::Label::new(Some(&label_text));
            label.set_xalign(0.0);
            label.set_margin_start(8);
            label.set_margin_end(8);
            label.set_margin_top(4);
            label.set_margin_bottom(4);
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&label));
            listbox.append(&row);
        }

        popover.set_child(Some(&listbox));

        let menu_button = gtk::MenuButton::new();
        menu_button.set_icon_name("view-more-symbolic");
        menu_button.set_popover(Some(&popover));
        menu_button.set_tooltip_text(Some(&t("Show suggestions")));
        menu_button.add_css_class("flat");
        set_a11y_label(&menu_button, &t("Show suggestions"));

        // Connect row activation to append suggestion to entry
        let entry_clone = entry.clone();
        let prefix_owned = prefix.to_string();
        let suggestions_owned: Vec<String> = suggestions.iter().take(5).cloned().collect();
        let popover_clone = popover.clone();
        listbox.connect_row_activated(move |_, row| {
            let index = row.index() as usize;
            if let Some(suggestion) = suggestions_owned.get(index) {
                let suggestion_with_prefix = format!("{}{}", prefix_owned, suggestion);
                let current = entry_clone.text();

                // Check if already present (tag-aware: names may contain spaces)
                let prefix_char = prefix_owned.chars().next().unwrap_or('+');
                let already_present = data::split_tag_input(&current, prefix_char)
                    .iter()
                    .any(|s| s == suggestion);

                if !already_present {
                    let new_text = if current.is_empty() {
                        suggestion_with_prefix
                    } else {
                        format!("{} {}", current.trim(), suggestion_with_prefix)
                    };
                    entry_clone.set_text(&new_text);
                }
            }
            popover_clone.popdown();
        });

        hbox.append(&menu_button);
    }

    (entry, hbox)
}

/// Suffix button on an `adw::EntryRow` listing the most used projects or
/// places; picking one appends it (`+name` / `@name`) unless already there.
fn add_tag_suggestions(row: &adw::EntryRow, suggestions: &[String], prefix: char) {
    if suggestions.is_empty() {
        return;
    }
    let popover = gtk::Popover::new();
    let listbox = gtk::ListBox::new();
    listbox.set_selection_mode(gtk::SelectionMode::None);
    listbox.add_css_class("boxed-list");
    let shown: Vec<String> = suggestions.iter().take(8).cloned().collect();
    for suggestion in &shown {
        let label = gtk::Label::builder()
            .label(format!("{prefix}{suggestion}"))
            .xalign(0.0)
            .margin_start(10)
            .margin_end(10)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        listbox.append(&label);
    }
    popover.set_child(Some(&listbox));

    let button = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text(t("Show suggestions"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .popover(&popover)
        .build();
    set_a11y_label(&button, &t("Show suggestions"));

    listbox.connect_row_activated(clone!(
        #[weak] row,
        #[weak] popover,
        move |_, list_row| {
            if let Some(suggestion) = shown.get(list_row.index() as usize) {
                let current = row.text();
                let present = data::split_tag_input(&current, prefix).iter().any(|s| s == suggestion);
                if !present {
                    let addition = format!("{prefix}{suggestion}");
                    let text = if current.trim().is_empty() {
                        addition
                    } else {
                        format!("{} {}", current.trim(), addition)
                    };
                    row.set_text(&text);
                }
            }
            popover.popdown();
        }
    ));
    row.add_suffix(&button);
}

/// Attach a live title-autocomplete popover to an existing entry.
///
/// The popover opens once the trimmed entry text reaches 2 characters and
/// shows up to 8 case-insensitive matches from `title_provider`. Down/Up
/// navigate, Enter selects, Escape closes (without consuming the
/// surrounding container's Escape handler when the popover is hidden).
/// Extract the suggestion title from an autocomplete row (the label is
/// either the row child itself or the first child of its hbox).
fn autocomplete_row_title(row: &gtk::ListBoxRow) -> Option<String> {
    let child = row.child()?;
    if let Ok(label) = child.clone().downcast::<gtk::Label>() {
        return Some(label.text().to_string());
    }
    let hbox = child.downcast::<gtk::Box>().ok()?;
    hbox.first_child()?
        .downcast::<gtk::Label>()
        .ok()
        .map(|label| label.text().to_string())
}

/// Like `attach_title_autocomplete`, but with an optional duplicate action:
/// when `on_duplicate` is set, each suggestion row gets a copy button that
/// duplicates the matched task (issue #6).
fn attach_title_autocomplete_with_duplicate(
    entry: &gtk::Entry,
    title_provider: Rc<dyn Fn() -> Vec<String>>,
    on_duplicate: Option<Rc<dyn Fn(String)>>,
) {
    let popover = gtk::Popover::new();
    popover.set_parent(entry);
    popover.set_autohide(false);
    popover.set_position(gtk::PositionType::Bottom);
    popover.set_has_arrow(false);

    let listbox = gtk::ListBox::new();
    listbox.set_selection_mode(gtk::SelectionMode::Single);

    let scroller = gtk::ScrolledWindow::builder()
        .child(&listbox)
        .min_content_height(40)
        .max_content_height(280)
        .propagate_natural_height(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    popover.set_child(Some(&scroller));

    let popover = Rc::new(popover);
    let listbox = Rc::new(listbox);

    let rebuild: Rc<dyn Fn()> = {
        let listbox = Rc::clone(&listbox);
        let popover = Rc::clone(&popover);
        let provider = Rc::clone(&title_provider);
        let entry_weak = entry.downgrade();
        let on_duplicate = on_duplicate.clone();
        Rc::new(move || {
            let Some(entry) = entry_weak.upgrade() else { return; };
            let text = entry.text().to_string();
            let trimmed = text.trim();

            while let Some(child) = listbox.first_child() {
                listbox.remove(&child);
            }

            if trimmed.chars().count() < 2 {
                popover.popdown();
                return;
            }

            let needle = trimmed.to_lowercase();
            let titles = provider();
            let mut count = 0;
            for title in &titles {
                if title == trimmed {
                    continue;
                }
                if !title.to_lowercase().contains(&needle) {
                    continue;
                }
                let label = gtk::Label::builder()
                    .label(title)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .hexpand(true)
                    .build();
                label.set_margin_start(8);
                label.set_margin_end(8);
                label.set_margin_top(4);
                label.set_margin_bottom(4);

                let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                hbox.append(&label);

                if let Some(on_duplicate) = on_duplicate.as_ref() {
                    let copy_btn = gtk::Button::builder()
                        .icon_name("edit-copy-symbolic")
                        .tooltip_text(t("Duplicate task"))
                        .build();
                    copy_btn.add_css_class("flat");
                    copy_btn.set_valign(gtk::Align::Center);
                    set_a11y_label(&copy_btn, &t("Duplicate task"));
                    let on_duplicate = Rc::clone(on_duplicate);
                    let title_for_copy = title.clone();
                    let popover_for_copy = Rc::clone(&popover);
                    let entry_for_copy = entry.clone();
                    copy_btn.connect_clicked(move |_| {
                        popover_for_copy.popdown();
                        entry_for_copy.set_text("");
                        on_duplicate(title_for_copy.clone());
                    });
                    hbox.append(&copy_btn);
                }

                let row = gtk::ListBoxRow::new();
                row.set_child(Some(&hbox));
                listbox.append(&row);
                count += 1;
                if count >= 8 {
                    break;
                }
            }

            if count == 0 {
                popover.popdown();
            } else {
                // Popover auf Entry-Breite bringen — sonst kollabiert das
                // ScrolledWindow auf Minimalbreite und alle Titel
                // ellipsieren zu „…".
                popover.set_size_request(entry.width(), -1);
                popover.popup();
            }
        })
    };

    let rebuild_for_change = Rc::clone(&rebuild);
    entry.connect_changed(move |_| {
        rebuild_for_change();
    });


    let popover_for_row = Rc::clone(&popover);
    let entry_for_row = entry.clone();
    listbox.connect_row_activated(move |_, row| {
        if let Some(title) = autocomplete_row_title(row) {
            entry_for_row.set_text(&title);
            entry_for_row.set_position(-1);
        }
        popover_for_row.popdown();
    });

    let key_ctl = gtk::EventControllerKey::new();
    key_ctl.set_propagation_phase(gtk::PropagationPhase::Capture);
    let listbox_for_key = Rc::clone(&listbox);
    let popover_for_key = Rc::clone(&popover);
    let entry_for_key = entry.clone();
    key_ctl.connect_key_pressed(move |_, key, _, _| {
        if !popover_for_key.is_visible() {
            return glib::Propagation::Proceed;
        }
        match key {
            gdk::Key::Down => {
                // Nicht-selektierbare Zeilen (Semantik-Header) überspringen.
                let mut idx = match listbox_for_key.selected_row() {
                    Some(row) => row.index() + 1,
                    None => 0,
                };
                let next = loop {
                    match listbox_for_key.row_at_index(idx) {
                        Some(row) if row.is_selectable() => break Some(row),
                        Some(_) => idx += 1,
                        None => break listbox_for_key
                            .row_at_index(0)
                            .filter(|row| row.is_selectable()),
                    }
                };
                if let Some(row) = next {
                    listbox_for_key.select_row(Some(&row));
                }
                glib::Propagation::Stop
            }
            gdk::Key::Up => {
                let mut idx = match listbox_for_key.selected_row() {
                    Some(row) => row.index() - 1,
                    None => -1,
                };
                let prev = loop {
                    if idx < 0 {
                        break None;
                    }
                    match listbox_for_key.row_at_index(idx) {
                        Some(row) if row.is_selectable() => break Some(row),
                        _ => idx -= 1,
                    }
                };
                if let Some(row) = prev {
                    listbox_for_key.select_row(Some(&row));
                }
                glib::Propagation::Stop
            }
            gdk::Key::Return | gdk::Key::KP_Enter => {
                if let Some(row) = listbox_for_key.selected_row() {
                    if let Some(title) = autocomplete_row_title(&row) {
                        entry_for_key.set_text(&title);
                        entry_for_key.set_position(-1);
                    }
                    popover_for_key.popdown();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            gdk::Key::Escape => {
                popover_for_key.popdown();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    entry.add_controller(key_ctl);

    // Pop down when the entry is hidden so the popover doesn't linger above
    // a closed dialog.
    let popover_for_unmap = Rc::clone(&popover);
    entry.connect_unmap(move |_| {
        popover_for_unmap.popdown();
    });
}

pub fn build_ui(app: &Application, debug_mode: bool) -> Result<()> {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&(
        "@keyframes pulse {
            0% { opacity: 1.0; }
            50% { opacity: 0.3; }
            100% { opacity: 1.0; }
        }
        .pulse {
            animation: pulse 1s infinite;
        }
        .selected-row {
            background-color: alpha(@accent_bg_color, 0.15);
            border-radius: 6px;
        }
        .compact-touch {
            min-width: 44px;
            min-height: 44px;
        }
        checkbutton.compact-touch {
            min-width: 0;
            min-height: 0;
            padding: 10px 4px;
        }
        .project-bar {
            min-width: 4px;
            border-radius: 2px;
            margin-top: 4px;
            margin-bottom: 4px;
        }
        .project-color-none { background-color: transparent; }
        menubutton.filter-active > button {
            color: @accent_color;
            background-color: alpha(@accent_bg_color, 0.15);
        }
        .row-actions button {
            min-height: 26px;
            min-width: 26px;
            padding: 0 4px;
            opacity: 0.55;
        }
        .row-actions button:hover,
        .row-actions button:focus-visible {
            opacity: 1;
        }
        .row-actions image {
            -gtk-icon-size: 14px;
        }
        .note-view, .note-view text {
            background-color: transparent;
        }
        .color-dot {
            min-width: 14px;
            min-height: 14px;
            border-radius: 7px;
        }
"
        .to_string()
        + &colors::PALETTE
            .iter()
            .map(|c| format!(".project-color-{} {{ background-color: {}; }}\n", c.key, c.hex))
            .collect::<String>()),
    );
    gtk::style_context_add_provider_for_display(
        &gdk::Display::default().expect("Could not connect to a display."),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    // Gespeicherte Fenstergröße wiederherstellen. Position und Arbeitsfläche
    // bestimmt unter Wayland ausschließlich der Compositor — GTK4 bietet
    // dafür bewusst keine API mehr.
    let saved_prefs = load_preferences();
    let mut start_width = saved_prefs.window_width.filter(|w| *w > 0).unwrap_or(560);
    let mut start_height = saved_prefs.window_height.filter(|h| *h > 0).unwrap_or(780);
    // Auf kleinen Bildschirmen (Linux-Smartphones, Issue #12) passt die
    // gespeicherte Desktop-Größe nicht aufs Display: begrenzen und
    // gleich maximiert starten.
    let mut small_screen = false;
    if let Some(display) = gdk::Display::default()
        && let Some(monitor) = display.monitors().item(0).and_downcast::<gdk::Monitor>()
    {
        let geometry = monitor.geometry();
        if geometry.width() > 0 {
            start_width = start_width.min(geometry.width());
            small_screen = geometry.width() < 560;
        }
        if geometry.height() > 0 {
            start_height = start_height.min(geometry.height());
        }
    }
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(t("Tododay"))
        .default_width(start_width)
        .default_height(start_height)
        .width_request(360)
        .height_request(294)
        .build();
    if saved_prefs.window_maximized || small_screen {
        window.maximize();
    }

    // Titel darf schrumpfen: auf schmalen Fenstern (Issue #12) würde ein
    // nicht kürzbarer Titel die Kopfzeile über die Fensterbreite drücken.
    let title_label = gtk::Label::builder()
        .label(t("Tododay"))
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    let header = adw::HeaderBar::builder()
        .title_widget(&title_label)
        .build();

    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text(t("Search…"))
        .hexpand(true)
        .margin_start(12)
        .margin_end(12)
        .margin_top(6)
        .margin_bottom(6)
        .build();

    let search_revealer = gtk::Revealer::builder()
        .child(&search_entry)
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .build();

    // Hauptmenü (Hamburger): Einstellungen und Tastenkürzel-Fenster;
    // primary=true öffnet es zusätzlich per F10.
    let menu_model = gio::Menu::new();
    menu_model.append(Some(&t("Select")), Some("app.select-tasks"));
    menu_model.append(Some(&t("Reload")), Some("app.reload"));
    menu_model.append(Some(&t("Settings")), Some("app.open-settings"));
    menu_model.append(Some(&t("Keyboard Shortcuts")), Some("app.shortcuts"));
    menu_model.append(Some(&t("Send Feedback")), Some("app.feedback"));
    menu_model.append(Some(&t("About Tododay")), Some("app.about"));

    let menu_btn = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text(t("Main menu"))
        .menu_model(&menu_model)
        .primary(true)
        .build();
    menu_btn.add_css_class("flat");
    set_a11y_label(&menu_btn, &t("Main menu"));
    header.pack_start(&menu_btn);

    let add_task_btn = gtk::ToggleButton::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text(t("Add"))
        .build();
    add_task_btn.add_css_class("flat");
    set_a11y_label(&add_task_btn, &t("Add"));
    header.pack_end(&add_task_btn);

    let search_btn = gtk::ToggleButton::builder()
        .icon_name("system-search-symbolic")
        .tooltip_text(t("Search…"))
        .build();
    search_btn.add_css_class("flat");
    set_a11y_label(&search_btn, &t("Search…"));
    header.pack_end(&search_btn);

    // Sort and filter in one header button (instead of a row of dropdowns).
    let options_btn = gtk::MenuButton::builder()
        .icon_name("view-sort-descending-symbolic")
        .tooltip_text(t("Sort and filter"))
        .build();
    options_btn.add_css_class("flat");
    set_a11y_label(&options_btn, &t("Sort and filter"));
    header.pack_end(&options_btn);

    let refresh_btn = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text(t("Reload (Ctrl+R)"))
        .build();
    refresh_btn.add_css_class("flat");
    set_a11y_label(&refresh_btn, &t("Reload (Ctrl+R)"));
    header.pack_end(&refresh_btn);

    let select_btn = gtk::ToggleButton::builder()
        .icon_name("object-select-symbolic")
        .tooltip_text(t("Select"))
        .build();
    select_btn.add_css_class("flat");
    set_a11y_label(&select_btn, &t("Select"));
    header.pack_end(&select_btn);

    let overlay = adw::ToastOverlay::new();
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    let store = gio::ListStore::new::<BoxedAnyObject>();
    let state = Rc::new(AppState::new(&window, &overlay, &store, debug_mode));

    // Fenstergröße und Maximiert-Zustand beim Schließen speichern.
    // default-width/-height verfolgen in GTK4 die aktuelle (unmaximierte)
    // Größe, daher genügt das Auslesen im close_request.
    let state_for_close = Rc::clone(&state);
    window.connect_close_request(move |win| {
        let mut prefs = state_for_close.preferences.borrow_mut();
        prefs.window_width = Some(win.default_width());
        prefs.window_height = Some(win.default_height());
        prefs.window_maximized = win.is_maximized();
        let _ = write_preferences(&prefs);
        glib::Propagation::Proceed
    });

    // Neue To-do Eingabezeile unter den Filtereinstellungen
    let new_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    new_row.set_margin_start(12);
    new_row.set_margin_end(12);
    new_row.set_margin_top(6);
    new_row.set_margin_bottom(6);

    let new_entry = gtk::Entry::new();
    new_entry.set_placeholder_text(Some(&t("New To-do…")));
    new_entry.set_hexpand(true);
    new_row.append(&new_entry);

    let search_btn_for_stop = search_btn.clone();
    let state_for_stop = Rc::clone(&state);
    search_entry.connect_stop_search(move |entry| {
        entry.set_text("");
        *state_for_stop.search_term.borrow_mut() = String::new();
        state_for_stop.repopulate_store();
        search_btn_for_stop.set_active(false);
    });

    let state_for_search = Rc::clone(&state);
    search_entry.connect_search_changed(move |entry| {
        *state_for_search.search_term.borrow_mut() = entry.text().to_string();
        state_for_search.repopulate_store();
    });

    let search_revealer_clone = search_revealer.clone();
    let search_entry_focus = search_entry.clone();
    let add_task_btn_clone = add_task_btn.clone();
    let state_for_search_toggle = Rc::clone(&state);
    search_btn.connect_toggled(move |btn| {
        let active = btn.is_active();
        search_revealer_clone.set_reveal_child(active);
        if active {
            search_entry_focus.grab_focus();
            add_task_btn_clone.set_active(false);
        } else {
            search_entry_focus.set_text("");
            *state_for_search_toggle.search_term.borrow_mut() = String::new();
            state_for_search_toggle.repopulate_store();
        }
    });

    let add_task_btn_for_esc = add_task_btn.clone();
    let new_entry_key_controller = gtk::EventControllerKey::new();
    new_entry_key_controller.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            add_task_btn_for_esc.set_active(false);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    new_entry.add_controller(new_entry_key_controller);

    if state.title_autocomplete_enabled() {
        let provider_state = Rc::clone(&state);
        let title_provider: Rc<dyn Fn() -> Vec<String>> =
            Rc::new(move || provider_state.collect_existing_titles());
        let duplicate_state = Rc::downgrade(&state);
        let on_duplicate: Rc<dyn Fn(String)> = Rc::new(move |title| {
            if let Some(state) = duplicate_state.upgrade() {
                state.duplicate_by_title(&title);
            }
        });
        attach_title_autocomplete_with_duplicate(
            &new_entry,
            title_provider,
            Some(on_duplicate),
        );
    }

    let add_btn = gtk::Button::with_label(&t("Add"));
    add_btn.add_css_class("suggested-action");
    new_row.append(&add_btn);

    let options_popover = gtk::Popover::new();
    options_btn.set_popover(Some(&options_popover));
    // Rebuilt on every open: the project/place lists follow the file.
    options_popover.connect_show(clone!(#[weak] state, move |popover| {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
        panel.append(&build_sort_section(&state));
        panel.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        panel.append(&build_filter_panel(&state));
        popover.set_child(Some(&panel));
    }));
    state.filter_button.replace(Some(options_btn.clone()));
    state.update_filter_button();

    // "My Day | All Tasks" as GNOME view switcher: in the header bar on wide
    // windows, as a bottom bar on phones (see the breakpoint below). The
    // stack only provides the two pages; both views share one task list.
    let view_stack = adw::ViewStack::new();
    view_stack.add_titled_with_icon(
        &gtk::Box::new(gtk::Orientation::Vertical, 0),
        Some("myday"),
        &t("My Day"),
        "starred-symbolic",
    );
    view_stack.add_titled_with_icon(
        &gtk::Box::new(gtk::Orientation::Vertical, 0),
        Some("all"),
        &t("All Tasks"),
        "view-list-symbolic",
    );
    view_stack.set_visible_child_name(if state.myday_view() { "myday" } else { "all" });
    view_stack.set_visible(false);
    view_stack.connect_visible_child_name_notify(clone!(#[weak] state, move |stack| {
        state.set_myday_view(stack.visible_child_name().as_deref() == Some("myday"));
    }));
    *state.view_stack.borrow_mut() = Some(view_stack.clone());
    let view_switcher = adw::ViewSwitcher::builder()
        .stack(&view_stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    header.set_title_widget(Some(&view_switcher));

    let add_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    add_column.append(&new_row);

    let add_revealer = gtk::Revealer::builder()
        .child(&add_column)
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .build();

    let add_revealer_clone = add_revealer.clone();
    let new_entry_clone = new_entry.clone();
    let search_btn_clone2 = search_btn.clone();
    add_task_btn.connect_toggled(move |btn| {
        let active = btn.is_active();
        add_revealer_clone.set_reveal_child(active);
        if active {
            new_entry_clone.grab_focus();
            search_btn_clone2.set_active(false);
        }
    });

    let state_for_add = Rc::clone(&state);
    let new_entry_for_add = new_entry.clone();
    add_btn.connect_clicked(move |_| {
        state_for_add.handle_add_submission(&new_entry_for_add);
    });

    // Enter im Textfeld soll ebenfalls das To-do anlegen
    let state_for_add2 = Rc::clone(&state);
    let new_entry_for_add2 = new_entry.clone();
    new_entry.connect_activate(move |_| {
        state_for_add2.handle_add_submission(&new_entry_for_add2);
    });

    // Aktionsleiste für den Mehrfachauswahl-Modus (Issue #8)
    let selection_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    selection_row.set_margin_start(12);
    selection_row.set_margin_end(12);
    selection_row.set_margin_top(6);
    selection_row.set_margin_bottom(6);

    let selection_count = gtk::Label::builder()
        .label(t("{} selected").replace("{}", "0"))
        .xalign(0.0)
        .build();
    selection_count.add_css_class("dim-label");
    selection_row.append(&selection_count);

    let selection_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    selection_spacer.set_hexpand(true);
    selection_row.append(&selection_spacer);

    let bulk_complete_btn = gtk::Button::with_label(&t("Complete"));
    selection_row.append(&bulk_complete_btn);

    let bulk_reopen_btn = gtk::Button::with_label(&t("Reopen"));
    selection_row.append(&bulk_reopen_btn);

    // Fälligkeits-Popover mit den vier bekannten Zielen
    let due_popover_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let bulk_due_today_btn = gtk::Button::with_label(&t("Set due date to today"));
    let bulk_due_tomorrow_btn = gtk::Button::with_label(&t("Postpone to tomorrow"));
    let bulk_due_weekend_btn = gtk::Button::with_label(&t("Postpone to weekend"));
    let bulk_due_sometime_btn = gtk::Button::with_label(&t("Postpone to 'sometimes'"));
    for btn in [
        &bulk_due_today_btn,
        &bulk_due_tomorrow_btn,
        &bulk_due_weekend_btn,
        &bulk_due_sometime_btn,
    ] {
        btn.add_css_class("flat");
        due_popover_box.append(btn);
    }
    let due_popover = gtk::Popover::builder().child(&due_popover_box).build();
    let bulk_due_btn = gtk::MenuButton::builder()
        .label(t("Due…"))
        .popover(&due_popover)
        .build();
    selection_row.append(&bulk_due_btn);

    let bulk_assign_btn = gtk::Button::with_label(&t("Assign"));
    selection_row.append(&bulk_assign_btn);

    let bulk_delete_btn = gtk::Button::with_label(&t("Delete"));
    bulk_delete_btn.add_css_class("destructive-action");
    selection_row.append(&bulk_delete_btn);

    let selection_revealer = gtk::Revealer::builder()
        .child(&selection_row)
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .build();

    *state.selection_bar.borrow_mut() = Some(selection_revealer.clone());
    *state.selection_count_label.borrow_mut() = Some(selection_count.clone());
    *state.selection_toggle.borrow_mut() = Some(select_btn.clone());

    select_btn.connect_toggled(clone!(#[weak] state, move |btn| {
        state.set_selection_mode(btn.is_active());
        // With a narrow header the button lives in the main menu and only
        // shows in the header while selecting, so it can be switched off again.
        if state.narrow_header.get() {
            btn.set_visible(btn.is_active());
        }
    }));
    let select_action = gio::SimpleAction::new("select-tasks", None);
    select_action.connect_activate(clone!(#[weak] select_btn, move |_, _| {
        select_btn.set_active(!select_btn.is_active());
    }));
    app.add_action(&select_action);

    bulk_complete_btn.connect_clicked(clone!(#[weak] state, move |_| {
        state.bulk_complete(true);
    }));
    bulk_reopen_btn.connect_clicked(clone!(#[weak] state, move |_| {
        state.bulk_complete(false);
    }));
    bulk_delete_btn.connect_clicked(clone!(#[weak] state, move |_| {
        state.bulk_delete();
    }));
    bulk_assign_btn.connect_clicked(clone!(#[weak] state, move |_| {
        state.bulk_assign();
    }));
    bulk_due_today_btn.connect_clicked(clone!(#[weak] state, #[weak] due_popover, move |_| {
        due_popover.popdown();
        state.bulk_set_due(data::DueTarget::Today);
    }));
    bulk_due_tomorrow_btn.connect_clicked(clone!(#[weak] state, #[weak] due_popover, move |_| {
        due_popover.popdown();
        state.bulk_set_due(data::DueTarget::Tomorrow);
    }));
    bulk_due_weekend_btn.connect_clicked(clone!(#[weak] state, #[weak] due_popover, move |_| {
        due_popover.popdown();
        state.bulk_set_due(data::DueTarget::Weekend);
    }));
    bulk_due_sometime_btn.connect_clicked(clone!(#[weak] state, #[weak] due_popover, move |_| {
        due_popover.popdown();
        state.bulk_set_due(data::DueTarget::Sometime);
    }));

    // Erzeuge das vertikale Content-Layout noch vor dem Einfügen der neuen Zeile
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&search_revealer);
    content.append(&add_revealer);
    content.append(&selection_revealer);
    content.append(&overlay);

    let list_view = create_list_view(&state);
    *state.list_view.borrow_mut() = Some(list_view.clone());

    // Add keyboard controller to skip headers when navigating
    let nav_controller = gtk::EventControllerKey::new();
    let nav_state = Rc::clone(&state);
    nav_controller.connect_key_pressed(move |_, keyval, _, _| {
        if keyval != gdk::Key::Up && keyval != gdk::Key::Down {
            return glib::Propagation::Proceed;
        }

        let Some(list_view) = nav_state.list_view.borrow().as_ref().cloned() else {
            return glib::Propagation::Proceed;
        };
        let Some(model) = list_view.model() else {
            return glib::Propagation::Proceed;
        };
        let Ok(selection) = model.downcast::<gtk::SingleSelection>() else {
            return glib::Propagation::Proceed;
        };

        let current = selection.selected();
        let n_items = nav_state.store.n_items();
        if n_items == 0 {
            return glib::Propagation::Proceed;
        }

        let direction: i32 = if keyval == gdk::Key::Up { -1 } else { 1 };

        // Start position: from current if valid, otherwise before first/after last
        let start_pos: i32 = if current == gtk::INVALID_LIST_POSITION {
            if direction > 0 { -1 } else { n_items as i32 }
        } else {
            current as i32
        };

        // Find next non-header item
        let mut pos = start_pos + direction;
        loop {
            // Check bounds
            if pos < 0 || pos >= n_items as i32 {
                return glib::Propagation::Stop;
            }

            // Check if this position is an item (not a header);
            // Picker-Zeilen („Mein Tag" planen) sind ebenfalls anwählbar.
            if let Some(obj) = nav_state.store.item(pos as u32)
                && let Ok(boxed) = obj.downcast::<BoxedAnyObject>() {
                    let entry = boxed.borrow::<ListEntry>();
                    if matches!(&*entry, ListEntry::Item(_) | ListEntry::PickerItem(_)) {
                        selection.set_selected(pos as u32);
                        list_view.scroll_to(pos as u32, gtk::ListScrollFlags::NONE, None);
                        return glib::Propagation::Stop;
                    }
                }

            // Move to next position
            pos += direction;
        }
    });
    list_view.add_controller(nav_controller);

    let scrolled = gtk::ScrolledWindow::builder()
        .child(&list_view)
        .vexpand(true)
        .hexpand(true)
        .build();
    *state.scrolled_window.borrow_mut() = Some(scrolled.clone());
    overlay.set_child(Some(&scrolled));

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));

    let switcher_bar = adw::ViewSwitcherBar::builder().stack(&view_stack).build();
    toolbar_view.add_bottom_bar(&switcher_bar);
    content.append(&view_stack);

    window.set_content(Some(&toolbar_view));

    // ESC-Taste zum Schließen der Revealer, ? für Hilfe, Ctrl+N/F für Aktionen
    let key_controller = gtk::EventControllerKey::new();
    let search_btn_esc = search_btn.clone();
    let add_task_btn_esc = add_task_btn.clone();
    let state_for_keys = Rc::clone(&state);
    key_controller.connect_key_pressed(move |_, key, _, modifiers| {
        let has_ctrl = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
        
        if key == gdk::Key::Escape {
            if state_for_keys.selection_mode.get() {
                state_for_keys.set_selection_mode(false);
                return glib::Propagation::Stop;
            }
            search_btn_esc.set_active(false);
            add_task_btn_esc.set_active(false);
            glib::Propagation::Stop
        } else if key == gdk::Key::question && !has_ctrl {
            state_for_keys.show_shortcuts_window();
            glib::Propagation::Stop
        } else if has_ctrl && (key == gdk::Key::n || key == gdk::Key::N) {
            add_task_btn_esc.set_active(!add_task_btn_esc.is_active());
            glib::Propagation::Stop
        } else if has_ctrl && (key == gdk::Key::f || key == gdk::Key::F) {
            search_btn_esc.set_active(!search_btn_esc.is_active());
            glib::Propagation::Stop
        } else if has_ctrl && (key == gdk::Key::z || key == gdk::Key::Z) {
            state_for_keys.enqueue(WriteJob::Undo);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(key_controller);

    // Setze Fokus direkt ins neue Eingabefeld beim Start
    // new_entry.grab_focus();

    // Wenn das Fenster den Fokus erhält, setze den Cursor in das Eingabefeld
    // let new_entry_for_focus = new_entry.clone();
    // window.connect_notify_local(Some("is-active"), move |window, _| {
    //     if window.is_active() {
    //         new_entry_for_focus.grab_focus();
    //     }
    // });

    let refresh_action = gio::SimpleAction::new("reload", None);
    refresh_action.connect_activate(clone!(#[weak] state, move |_, _| {
        state.refresh_in_background();
    }));
    app.add_action(&refresh_action);
    app.set_accels_for_action("app.reload", &["<Primary>r"]);

    let settings_action = gio::SimpleAction::new("open-settings", None);
    let state_for_settings_action = Rc::clone(&state);
    settings_action.connect_activate(move |_, _| {
        state_for_settings_action.show_settings_dialog();
    });
    app.add_action(&settings_action);
    app.set_accels_for_action("app.open-settings", &["<Primary>comma"]);

    let shortcuts_action = gio::SimpleAction::new("shortcuts", None);
    let state_for_shortcuts_action = Rc::clone(&state);
    shortcuts_action.connect_activate(move |_, _| {
        state_for_shortcuts_action.show_shortcuts_window();
    });
    app.add_action(&shortcuts_action);
    app.set_accels_for_action("app.shortcuts", &["<Primary>question", "F1"]);

    let feedback_action = gio::SimpleAction::new("feedback", None);
    let state_for_feedback_action = Rc::clone(&state);
    feedback_action.connect_activate(move |_, _| {
        state_for_feedback_action.show_feedback_dialog();
    });
    app.add_action(&feedback_action);

    let about_action = gio::SimpleAction::new("about", None);
    let window_for_about = window.clone();
    about_action.connect_activate(move |_, _| {
        show_about_dialog(&window_for_about);
    });
    app.add_action(&about_action);

    let close_action = gio::SimpleAction::new("close-window", None);
    let window_for_close = window.clone();
    close_action.connect_activate(move |_, _| {
        window_for_close.close();
    });
    app.add_action(&close_action);
    app.set_accels_for_action("app.close-window", &["<Primary>w", "<Primary>q", "<Alt>F4"]);

    refresh_btn.connect_clicked(clone!(#[weak] app, move |_| {
        app.activate_action("app.reload", None);
    }));

    // Keep state alive for the window lifetime so weak references can upgrade.
    unsafe {
        window.set_data("app-state", state.clone());
    }

    // Kompaktmodus (Issue #12): Linux-Smartphones haben rund 360 px logische
    // Breite. Unter 480 px wechseln die To-do-Zeilen auf ein Überlaufmenü,
    // die Auswahlleiste auf Ikonen und die Filterleiste lässt das Sort-Label weg.
    let bulk_text_buttons: Vec<(gtk::Button, &'static str, String)> = vec![
        (bulk_complete_btn.clone(), "object-select-symbolic", t("Complete")),
        (bulk_reopen_btn.clone(), "edit-undo-symbolic", t("Reopen")),
        (bulk_assign_btn.clone(), "document-edit-symbolic", t("Assign")),
        (bulk_delete_btn.clone(), "user-trash-symbolic", t("Delete")),
    ];
    // Two widths: below ~640 sp the header no longer fits the view switcher
    // and all buttons, so it switches to its narrow form (switcher in the
    // bottom bar, Select and Reload in the main menu). Below 480 px the
    // task rows switch to the phone layout as well. One handler sets the
    // whole layout from the active breakpoint, so the order in which GTK
    // swaps breakpoints doesn't matter.
    let header_breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        640.0,
        adw::LengthUnit::Sp,
    ));
    let phone_breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        480.0,
        adw::LengthUnit::Px,
    ));
    window.add_breakpoint(header_breakpoint.clone());
    window.add_breakpoint(phone_breakpoint.clone());

    let apply_layout = {
        let state = Rc::clone(&state);
        let bulk_buttons = bulk_text_buttons.clone();
        let due_btn = bulk_due_btn.clone();
        let header = header.clone();
        let switcher_bar = switcher_bar.clone();
        let view_switcher = view_switcher.clone();
        let title_label = title_label.clone();
        let refresh_btn = refresh_btn.clone();
        let select_btn = select_btn.clone();
        let phone_breakpoint = phone_breakpoint.clone();
        let header_breakpoint = header_breakpoint.clone();
        move |window: &adw::ApplicationWindow| {
            let current = window.current_breakpoint();
            let compact = current.as_ref() == Some(&phone_breakpoint);
            let narrow = compact || current.as_ref() == Some(&header_breakpoint);

            state.narrow_header.set(narrow);
            if narrow {
                header.set_title_widget(Some(&title_label));
            } else {
                header.set_title_widget(Some(&view_switcher));
            }
            switcher_bar.set_reveal(narrow);
            refresh_btn.set_visible(!narrow);
            select_btn.set_visible(!narrow || select_btn.is_active());

            state.set_compact(compact);
            // The selection bar's text buttons need ~520 px; GTK counts them
            // even while the bar is hidden, so switch to icons early.
            set_bulk_bar_compact(&bulk_buttons, &due_btn, narrow);
        }
    };
    window.connect_current_breakpoint_notify(apply_layout);

    window.present();

    if let Err(err) = state.reload() {
        let err_msg = err.to_string();
        let mut recovered = false;

        if err_msg == t("No database file configured. Please select or create one in the settings.")
            && let Some(fallback) = ensure_default_database() {
                data::set_todo_path(fallback.clone());
                {
                    let mut prefs = state.preferences.borrow_mut();
                    prefs.db_path = Some(fallback.to_string_lossy().into_owned());
                    let _ = write_preferences(&prefs);
                }
                if state.reload().is_ok() {
                    recovered = true;
                }
            }

        if !recovered {
            let msg = if err_msg == t("No database file configured. Please select or create one in the settings.") {
                err_msg
            } else {
                format!("{}\n{}", t("Could not load To-dos: {}").replace("{}", &err_msg), t("Please select a valid file in settings."))
            };
            state.show_error(&msg);
            state.show_settings_dialog();
        }
    }

    state.replay_journal();

    if let Err(err) = state.install_monitor() {
        state.show_error(&t("File monitoring not available: {}").replace("{}", &err.to_string()));
    }

    schedule_poll(Rc::clone(&state), 10);
    state.schedule_reminder_check();

    Ok(())
}

/// Auswahlleiste im Kompaktmodus (Issue #12): Text-Buttons werden zu
/// ikonenbasierten Buttons mit Tooltip, damit die Leiste auf 360 px passt.
fn set_bulk_bar_compact(
    text_buttons: &[(gtk::Button, &'static str, String)],
    due_button: &gtk::MenuButton,
    compact: bool,
) {
    for (button, icon_name, label) in text_buttons {
        set_a11y_label(button, label);
        if compact {
            button.set_icon_name(icon_name);
            button.set_tooltip_text(Some(label.as_str()));
        } else {
            button.set_label(label);
            button.set_tooltip_text(None);
        }
    }
    let due_label = t("Due…");
    set_a11y_label(due_button, &due_label);
    if compact {
        due_button.set_icon_name("x-office-calendar-symbolic");
        due_button.set_tooltip_text(Some(&due_label));
    } else {
        due_button.set_label(&due_label);
        due_button.set_tooltip_text(None);
    }
}

/// Verdrahtet einen Zeilen-Button mit der Aufgabe der aktuell gebundenen
/// Zeile. Zeilen werden recycelt, deshalb wird das To-do erst beim Klick
/// aufgelöst.
fn wire_row_action<F>(
    button: &gtk::Button,
    list_item: &gtk::ListItem,
    state: &std::rc::Weak<AppState>,
    action: F,
) where
    F: Fn(&Rc<AppState>, &TodoItem) + 'static,
{
    let weak_item = list_item.downgrade();
    let weak_state = state.clone();
    button.connect_clicked(move |_| {
        let Some(list_item) = weak_item.upgrade() else {
            return;
        };
        let Some(obj) = list_item.item() else {
            return;
        };
        let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
            return;
        };
        let entry = todo_obj.borrow::<ListEntry>();
        let todo = match &*entry {
            ListEntry::Item(todo) => todo.clone(),
            _ => return,
        };
        drop(entry);
        if let Some(state) = weak_state.upgrade() {
            action(&state, &todo);
        }
    });
}

fn create_list_view(state: &Rc<AppState>) -> gtk::ListView {
    let factory = gtk::SignalListItemFactory::new();
    let state_weak = Rc::downgrade(state);
    let factory_state = state_weak.clone();

    factory.connect_setup(move |_, list_item_obj| {
        let Some(list_item) = list_item_obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::None);
        stack.set_hexpand(true);
        // Each row shows one page (heading, task or planning row); size it to
        // that page, not to the tallest one, so headings stay compact.
        stack.set_vhomogeneous(false);

        // Header row
        let header_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        header_box.set_margin_start(12);
        header_box.set_margin_end(12);
        header_box.set_margin_top(8);
        header_box.set_margin_bottom(4);
        let header_label = gtk::Label::builder()
            .xalign(0.0)
            .label("")
            .build();
        header_label.add_css_class("heading");
        header_label.add_css_class("dim-label");
        header_box.append(&header_label);
        stack.add_named(&header_box, Some("header"));

        // Todo row
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        container.set_homogeneous(false);
        container.set_margin_start(8);
        container.set_margin_end(12);
        container.set_margin_top(6);
        container.set_margin_bottom(6);

        // Project color bar (first project of the task)
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bar.add_css_class("project-bar");
        container.append(&bar);

        // Auswahl-Checkbox für den Mehrfachauswahl-Modus (nur dort sichtbar)
        let select_check = gtk::CheckButton::new();
        select_check.set_valign(gtk::Align::Center);
        select_check.set_visible(false);
        select_check.add_css_class("selection-mode");
        set_a11y_label(&select_check, &t("Select task"));
        container.append(&select_check);

        let check = gtk::CheckButton::new();
        check.set_valign(gtk::Align::Center);
        set_a11y_label(&check, &t("Mark as done"));
        container.append(&check);

        let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(2)
            .build();
        title.add_css_class("title-4");
        column.append(&title);

        let meta = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .hexpand(true)
            .build();

        // Details line: project/place/date on the left, the quick actions as
        // small, dimmed icons on the right (wide windows). On phones the "⋮"
        // menu at the right of the row replaces them.
        let meta_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        meta_line.append(&meta);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        actions.add_css_class("row-actions");
        actions.set_valign(gtk::Align::Center);
        actions.set_margin_end(-6);
        meta_line.append(&actions);
        column.append(&meta_line);

        column.set_hexpand(true);
        container.append(&column);

        let myday_btn = gtk::Button::builder()
            .icon_name("starred-symbolic")
            .tooltip_text(t("My Day"))
            .build();
        myday_btn.add_css_class("flat");
        set_a11y_label(&myday_btn, &t("My Day"));
        actions.append(&myday_btn);

        let today_btn = gtk::Button::builder()
            .icon_name("x-office-calendar-symbolic")
            .tooltip_text(t("Set due date to today"))
            .build();
        today_btn.add_css_class("flat");
        set_a11y_label(&today_btn, &t("Set due date to today"));
        actions.append(&today_btn);

        let tomorrow_btn = gtk::Button::builder()
            .icon_name("go-next-symbolic")
            .tooltip_text(t("Postpone to tomorrow"))
            .build();
        tomorrow_btn.add_css_class("flat");
        set_a11y_label(&tomorrow_btn, &t("Postpone to tomorrow"));
        actions.append(&tomorrow_btn);

        let weekend_btn = gtk::Button::builder()
            .icon_name("weather-clear-symbolic")
            .tooltip_text(t("Postpone to weekend"))
            .build();
        weekend_btn.add_css_class("flat");
        set_a11y_label(&weekend_btn, &t("Postpone to weekend"));
        actions.append(&weekend_btn);

        let sometimes_btn = gtk::Button::builder()
            .icon_name("alarm-symbolic")
            .tooltip_text(t("Postpone to 'sometimes'"))
            .build();
        sometimes_btn.add_css_class("flat");
        set_a11y_label(&sometimes_btn, &t("Postpone to 'sometimes'"));
        actions.append(&sometimes_btn);

        // Kompaktmodus (Issue #12): auf schmalen Fenstern ersetzt ein
        // Überlaufmenü die fünf Schnellaktionen.
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(t("More actions"))
            .build();
        menu_btn.set_valign(gtk::Align::Center);
        menu_btn.add_css_class("flat");
        set_a11y_label(&menu_btn, &t("More actions"));

        let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        menu_box.set_margin_top(6);
        menu_box.set_margin_bottom(6);
        menu_box.set_margin_start(6);
        menu_box.set_margin_end(6);
        let menu_myday_btn = gtk::Button::with_label(&t("My Day"));
        let menu_today_btn = gtk::Button::with_label(&t("Set due date to today"));
        let menu_tomorrow_btn = gtk::Button::with_label(&t("Postpone to tomorrow"));
        let menu_weekend_btn = gtk::Button::with_label(&t("Postpone to weekend"));
        let menu_nextweek_btn = gtk::Button::with_label(&t("Postpone to next week"));
        let menu_sometimes_btn = gtk::Button::with_label(&t("Postpone to 'sometimes'"));
        for btn in [
            &menu_myday_btn,
            &menu_today_btn,
            &menu_tomorrow_btn,
            &menu_weekend_btn,
            &menu_nextweek_btn,
            &menu_sometimes_btn,
        ] {
            btn.add_css_class("flat");
            btn.set_halign(gtk::Align::Fill);
            menu_box.append(btn);
        }
        let menu_popover = gtk::Popover::builder().child(&menu_box).build();
        menu_btn.set_popover(Some(&menu_popover));
        container.append(&menu_btn);

        stack.add_named(&container, Some("item"));

        // Picker row: "Mein Tag" planen — [+]-Button plus Titel/Metadaten
        let picker_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        picker_box.set_margin_start(8);
        let picker_bar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        picker_bar.add_css_class("project-bar");
        picker_box.append(&picker_bar);
        picker_box.set_margin_end(12);
        picker_box.set_margin_top(6);
        picker_box.set_margin_bottom(6);

        let picker_add_btn = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(t("Add to My Day"))
            .build();
        picker_add_btn.set_valign(gtk::Align::Center);
        picker_add_btn.add_css_class("flat");
        set_a11y_label(&picker_add_btn, &t("Add to My Day"));
        picker_box.append(&picker_add_btn);

        let picker_column = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let picker_title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .build();
        picker_column.append(&picker_title);

        let picker_meta = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .build();
        picker_column.append(&picker_meta);
        picker_box.append(&picker_column);

        stack.add_named(&picker_box, Some("picker"));
        list_item.set_child(Some(&stack));

        // Keyboard shortcuts for list items
        let key_controller = gtk::EventControllerKey::new();
        let state_item_key = factory_state.clone();
        let weak_list_item = list_item.downgrade();
        
        key_controller.connect_key_pressed(move |_, keyval, _, _| {
            let Some(list_item) = weak_list_item.upgrade() else { return glib::Propagation::Proceed; };
            let Some(obj) = list_item.item() else { return glib::Propagation::Proceed; };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else { return glib::Propagation::Proceed; };
            let entry = todo_obj.borrow::<ListEntry>();
            let Some(state) = state_item_key.upgrade() else { return glib::Propagation::Proceed; };
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                // Im Planungs-Picker übernimmt die Leertaste in „Mein Tag"
                // (wie das Plus); Enter öffnet den Bearbeiten-Dialog.
                ListEntry::PickerItem(todo) if keyval == gdk::Key::space => {
                    state.toggle_myday(todo);
                    return glib::Propagation::Stop;
                }
                _ => return glib::Propagation::Proceed,
            };

            // Im Auswahlmodus schaltet die Leertaste die Auswahl um;
            // andere Schnellaktionen sind dort deaktiviert.
            if state.selection_mode.get() {
                if keyval == gdk::Key::space {
                    state.toggle_selection_at(list_item.position());
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }

            let unicode = keyval.to_unicode();
            match keyval {
                gdk::Key::space => {
                    state.toggle_item(&todo, !todo.done);
                    glib::Propagation::Stop
                }
                gdk::Key::Delete | gdk::Key::KP_Delete => {
                    state.request_delete(&todo);
                    glib::Propagation::Stop
                }
                _ if unicode == Some('h') || unicode == Some('H') => {
                    state.set_due_today(&todo);
                    glib::Propagation::Stop
                }
                _ if unicode == Some('m') || unicode == Some('M') => {
                    state.set_due_tomorrow(&todo);
                    glib::Propagation::Stop
                }
                _ if unicode == Some('w') || unicode == Some('W') => {
                    state.set_due_weekend(&todo);
                    glib::Propagation::Stop
                }
                _ if unicode == Some('l') || unicode == Some('L') => {
                    state.set_due_next_week(&todo);
                    glib::Propagation::Stop
                }
                _ if unicode == Some('s') || unicode == Some('S') => {
                    state.set_due_sometimes(&todo);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        stack.add_controller(key_controller);

        unsafe {
            list_item.set_data("stack", stack.downgrade());
            list_item.set_data("header-label", header_label.downgrade());
            list_item.set_data("todo-check", check.downgrade());
            list_item.set_data("select-check", select_check.downgrade());
            list_item.set_data("todo-title", title.downgrade());
            list_item.set_data("todo-meta", meta.downgrade());
            list_item.set_data("todo-button", tomorrow_btn.downgrade());
            list_item.set_data("todo-menu-btn", menu_btn.downgrade());
            list_item.set_data("todo-myday-btn", myday_btn.downgrade());
            list_item.set_data("todo-today-btn", today_btn.downgrade());
            list_item.set_data("todo-weekend-btn", weekend_btn.downgrade());
            list_item.set_data("todo-sometimes-btn", sometimes_btn.downgrade());
            list_item.set_data("todo-actions", actions.downgrade());
            list_item.set_data("picker-title", picker_title.downgrade());
            list_item.set_data("picker-meta", picker_meta.downgrade());
            list_item.set_data("todo-bar", bar.downgrade());
            list_item.set_data("picker-bar", picker_bar.downgrade());
        }

        // Auswahl-Checkbox: Marker in die Auswahl aufnehmen/entfernen
        let select_list = list_item.downgrade();
        let select_state = factory_state.clone();
        select_check.connect_toggled(move |btn| {
            let Some(list_item) = select_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };
            drop(entry);

            // Zeilen-Hervorhebung direkt am Stack pflegen
            if let Some(stack) = btn
                .ancestor(gtk::Stack::static_type())
                .and_downcast::<gtk::Stack>()
            {
                if btn.is_active() {
                    stack.add_css_class("selected-row");
                } else {
                    stack.remove_css_class("selected-row");
                }
            }

            let Some(state) = select_state.upgrade() else {
                return;
            };
            if !state.selection_mode.get() {
                return;
            }
            let Some(marker) = todo.key.marker.as_deref() else {
                return;
            };
            let is_selected = state.selected_markers.borrow().contains(marker);
            if btn.is_active() == is_selected {
                return;
            }
            state.toggle_selection_marker(marker, btn.is_active());
        });

        let weak_list = list_item.downgrade();
        let state_for_handler = factory_state.clone();
        check.connect_toggled(move |btn| {
            let Some(list_item) = weak_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };
            if btn.is_active() == todo.done {
                return;
            }

            if let Some(state) = state_for_handler.upgrade() {
                if state.selection_mode.get() {
                    return;
                }
                state.toggle_item(&todo, btn.is_active());
            }
        });

        let myday_list = list_item.downgrade();
        let myday_state = factory_state.clone();
        myday_btn.connect_clicked(move |_| {
            let Some(list_item) = myday_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };

            if let Some(state) = myday_state.upgrade() {
                state.toggle_myday(&todo);
            }
        });

        let tomorrow_list = list_item.downgrade();
        let tomorrow_state = factory_state.clone();
        tomorrow_btn.connect_clicked(move |_| {
            let Some(list_item) = tomorrow_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };

            if let Some(state) = tomorrow_state.upgrade() {
                state.set_due_tomorrow(&todo);
            }
        });

        let weekend_list = list_item.downgrade();
        let weekend_state = factory_state.clone();
        weekend_btn.connect_clicked(move |_| {
            let Some(list_item) = weekend_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };

            if let Some(state) = weekend_state.upgrade() {
                state.set_due_weekend(&todo);
            }
        });

        let today_list = list_item.downgrade();
        let today_state = factory_state.clone();
        today_btn.connect_clicked(move |_| {
            let Some(list_item) = today_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };

            if let Some(state) = today_state.upgrade() {
                state.set_due_today(&todo);
            }
        });

        let sometimes_list = list_item.downgrade();
        let sometimes_state = factory_state.clone();
        sometimes_btn.connect_clicked(move |_| {
            let Some(list_item) = sometimes_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::Item(todo) => todo.clone(),
                _ => return,
            };

            if let Some(state) = sometimes_state.upgrade() {
                state.set_due_sometimes(&todo);
            }
        });

        wire_row_action(&menu_myday_btn, list_item, &factory_state, |state, todo| {
            state.toggle_myday(todo);
        });
        wire_row_action(&menu_today_btn, list_item, &factory_state, |state, todo| {
            state.set_due_today(todo);
        });
        wire_row_action(&menu_tomorrow_btn, list_item, &factory_state, |state, todo| {
            state.set_due_tomorrow(todo);
        });
        wire_row_action(&menu_weekend_btn, list_item, &factory_state, |state, todo| {
            state.set_due_weekend(todo);
        });
        wire_row_action(&menu_nextweek_btn, list_item, &factory_state, |state, todo| {
            state.set_due_next_week(todo);
        });
        wire_row_action(&menu_sometimes_btn, list_item, &factory_state, |state, todo| {
            state.set_due_sometimes(todo);
        });

        let picker_list = list_item.downgrade();
        let picker_state = factory_state.clone();
        picker_add_btn.connect_clicked(move |_| {
            let Some(list_item) = picker_list.upgrade() else {
                return;
            };
            let Some(obj) = list_item.item() else {
                return;
            };
            let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
                return;
            };
            let entry = todo_obj.borrow::<ListEntry>();
            let todo = match &*entry {
                ListEntry::PickerItem(todo) => todo.clone(),
                _ => return,
            };

            if let Some(state) = picker_state.upgrade() {
                state.toggle_myday(&todo);
            }
        });

    });

    let highlight_state = state_weak.clone();
    factory.connect_bind(move |_, list_item_obj| {
        let Some(list_item) = list_item_obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(obj) = list_item.item() else {
            return;
        };
        let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
            return;
        };
        let entry = todo_obj.borrow::<ListEntry>();
        // Überschriften weder hervorheben noch aktivieren; ListItems werden
        // wiederverwendet, daher bei jedem Bind neu setzen.
        let is_header = matches!(&*entry, ListEntry::Header(_));
        list_item.set_selectable(!is_header);
        list_item.set_activatable(!is_header);
        let Some(stack_ref_ptr) = (unsafe { list_item.data::<glib::WeakRef<gtk::Stack>>("stack") }) else {
            return;
        };
        let Some(stack) = unsafe { stack_ref_ptr.as_ref() }.upgrade() else {
            return;
        };

        // Für `visible_rows`: welcher Eintrag gerade in dieser Zeile steht.
        unsafe { stack.set_data(ROW_ENTRY_KEY, todo_obj.clone()) };

        let highlight_marker = highlight_state
            .upgrade()
            .and_then(|s| s.recently_updated.borrow().clone());
        let project_colors = highlight_state
            .upgrade()
            .map(|s| s.preferences.borrow().project_colors.clone())
            .unwrap_or_default();

        match &*entry {
            ListEntry::Header(label) => {
                stack.set_visible_child_name("header");
                stack.remove_css_class("selected-row");
                if let Some(header_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Label>>("header-label")
                }
                    && let Some(header_label) = unsafe { header_ref_ptr.as_ref() }.upgrade() {
                        header_label.set_text(label);
                    }
            }
            ListEntry::Item(todo) => {
                stack.set_visible_child_name("item");
                let is_highlighted = todo
                    .key
                    .marker
                    .as_ref()
                    .map(|m| highlight_marker.as_deref() == Some(m.as_str()))
                    .unwrap_or(false);

                if is_highlighted {
                    stack.add_css_class("pulse");
                } else {
                    stack.remove_css_class("pulse");
                }

                // Mehrfachauswahl: Sichtbarkeiten in BEIDEN Modi explizit
                // setzen, da Zeilen recycelt werden.
                let (selection_mode, is_selected) = highlight_state
                    .upgrade()
                    .map(|s| {
                        let mode = s.selection_mode.get();
                        let sel = mode
                            && todo
                                .key
                                .marker
                                .as_deref()
                                .map(|m| s.selected_markers.borrow().contains(m))
                                .unwrap_or(false);
                        (mode, sel)
                    })
                    .unwrap_or((false, false));

                let compact = highlight_state
                    .upgrade()
                    .map(|s| s.compact.get())
                    .unwrap_or(false);

                if is_selected {
                    stack.add_css_class("selected-row");
                } else {
                    stack.remove_css_class("selected-row");
                }

                if let Some(select_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::CheckButton>>("select-check")
                }
                    && let Some(select_widget) = unsafe { select_ref_ptr.as_ref() }.upgrade() {
                        select_widget.set_visible(selection_mode);
                        if select_widget.is_active() != is_selected {
                            select_widget.set_active(is_selected);
                        }
                    }

                for button_key in [
                    "todo-myday-btn",
                    "todo-today-btn",
                    "todo-button",
                    "todo-weekend-btn",
                    "todo-sometimes-btn",
                ] {
                    if let Some(btn_ref_ptr) = unsafe {
                        list_item.data::<glib::WeakRef<gtk::Button>>(button_key)
                    }
                        && let Some(btn) = unsafe { btn_ref_ptr.as_ref() }.upgrade() {
                            btn.set_visible(!selection_mode && !compact);
                        }
                }
                if let Some(box_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Box>>("todo-actions")
                }
                    && let Some(actions) = unsafe { box_ref_ptr.as_ref() }.upgrade() {
                        actions.set_visible(!selection_mode && !compact);
                    }

                // Gefüllter Stern = heute in "Mein Tag", leerer = nicht.
                if let Some(btn_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Button>>("todo-myday-btn")
                }
                    && let Some(btn) = unsafe { btn_ref_ptr.as_ref() }.upgrade() {
                        let in_myday = todo.myday == Some(Local::now().date_naive());
                        let (icon, tip) = if in_myday {
                            ("starred-symbolic", t("Remove from My Day"))
                        } else {
                            ("non-starred-symbolic", t("Add to My Day"))
                        };
                        btn.set_icon_name(icon);
                        btn.set_tooltip_text(Some(&tip));
                        set_a11y_label(&btn, &tip);
                    }

                if let Some(menu_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::MenuButton>>("todo-menu-btn")
                }
                    && let Some(menu_widget) = unsafe { menu_ref_ptr.as_ref() }.upgrade() {
                        menu_widget.set_visible(!selection_mode && compact);
                        if compact {
                            menu_widget.add_css_class("compact-touch");
                        } else {
                            menu_widget.remove_css_class("compact-touch");
                        }
                    }

                if let Some(check_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::CheckButton>>("todo-check")
                }
                    && let Some(check_widget) = unsafe { check_ref_ptr.as_ref() }.upgrade() {
                        check_widget.set_visible(!selection_mode);
                        if compact {
                            check_widget.add_css_class("compact-touch");
                        } else {
                            check_widget.remove_css_class("compact-touch");
                        }
                        if check_widget.is_active() != todo.done {
                            check_widget.set_active(todo.done);
                        }
                    }
                if let Some(title_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Label>>("todo-title")
                }
                    && let Some(title_widget) = unsafe { title_ref_ptr.as_ref() }.upgrade() {
                        title_widget.set_text(&todo.title);
                        if todo.done {
                            title_widget.add_css_class("dim-label");
                        } else {
                            title_widget.remove_css_class("dim-label");
                        }
                        // In "Mein Tag" bleiben erledigte Aufgaben (auch
                        // wiederkehrende, deren nächste Instanz sofort wieder
                        // aktiv auftaucht) durchgestrichen sichtbar.
                        let in_myday = highlight_state.upgrade().map(|s| s.myday_view()).unwrap_or(false);
                        if todo.done && in_myday {
                            let attrs = pango::AttrList::new();
                            attrs.insert(pango::AttrInt::new_strikethrough(true));
                            title_widget.set_attributes(Some(&attrs));
                        } else {
                            title_widget.set_attributes(None);
                        }
                    }
                if let Some(meta_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Label>>("todo-meta")
                }
                    && let Some(meta_widget) = unsafe { meta_ref_ptr.as_ref() }.upgrade() {
                        meta_widget.set_markup(&format_metadata(todo, &project_colors, Local::now().naive_local()));
                    }
                if let Some(bar_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Box>>("todo-bar")
                }
                    && let Some(bar) = unsafe { bar_ref_ptr.as_ref() }.upgrade() {
                        set_project_bar(&bar, &project_bar_class(todo, &project_colors));
                    }
            }
            ListEntry::PickerItem(todo) => {
                stack.set_visible_child_name("picker");
                stack.remove_css_class("pulse");
                stack.remove_css_class("selected-row");

                if let Some(title_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Label>>("picker-title")
                }
                    && let Some(title_widget) = unsafe { title_ref_ptr.as_ref() }.upgrade() {
                        title_widget.set_text(&todo.title);
                    }
                if let Some(meta_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Label>>("picker-meta")
                }
                    && let Some(meta_widget) = unsafe { meta_ref_ptr.as_ref() }.upgrade() {
                        meta_widget.set_markup(&format_metadata(todo, &project_colors, Local::now().naive_local()));
                    }
                if let Some(bar_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Box>>("picker-bar")
                }
                    && let Some(bar) = unsafe { bar_ref_ptr.as_ref() }.upgrade() {
                        set_project_bar(&bar, &project_bar_class(todo, &project_colors));
                    }
            }
        }
    });

    let model = gtk::SingleSelection::new(Some(state.store()));
    model.set_autoselect(false);
    model.set_can_unselect(true);
    let list_view = gtk::ListView::new(Some(model.clone()), Some(factory));
    list_view.set_single_click_activate(true);
    // single-click-activate wählt die Zeile unter dem Zeiger aus; ohne das
    // bliebe die Hervorhebung stehen, nachdem die Maus die Liste verlassen hat.
    let motion = gtk::EventControllerMotion::new();
    motion.connect_leave(move |_| model.set_selected(gtk::INVALID_LIST_POSITION));
    list_view.add_controller(motion);
    let activate_state = state_weak.clone();
    list_view.connect_activate(move |_, position| {
        if let Some(state) = activate_state.upgrade() {
            state.open_entry_at(position);
        }
    });
    list_view
}

/// Die Zeile der ListView fokussieren, die die y-Position `y` überdeckt.
fn focus_row_at(list_view: &gtk::ListView, y: f32) {
    let mut child = list_view.first_child();
    while let Some(row) = child {
        child = row.next_sibling();
        if !row.is_child_visible() || !row.is_focusable() {
            continue;
        }
        let Some(top) = row.compute_point(list_view, &gtk::graphene::Point::new(0.0, 0.0)) else {
            continue;
        };
        if top.y() <= y && y < top.y() + row.height() as f32 {
            row.grab_focus();
            return;
        }
    }
}

/// Die gerade sichtbaren Zeilen von oben nach unten, mit ihrem Objekt aus
/// dem Store und ihrer y-Position relativ zur ListView.
fn visible_rows(list_view: &gtk::ListView) -> Vec<(BoxedAnyObject, f32)> {
    if !list_view.is_mapped() {
        return Vec::new();
    }
    let height = list_view.height() as f32;
    let mut rows = Vec::new();
    let mut child = list_view.first_child();
    while let Some(row) = child {
        child = row.next_sibling();
        if !row.is_child_visible() {
            continue;
        }
        let Some(stack) = row.first_child() else { continue };
        let Some(obj) = (unsafe { stack.data::<BoxedAnyObject>(ROW_ENTRY_KEY) })
            .map(|ptr| unsafe { ptr.as_ref() }.clone())
        else {
            continue;
        };
        let Some(top) = row.compute_point(list_view, &gtk::graphene::Point::new(0.0, 0.0)) else {
            continue;
        };
        let y = top.y();
        if y + row.height() as f32 > 0.0 && y < height {
            rows.push((obj, y));
        }
    }
    rows.sort_by(|a, b| a.1.total_cmp(&b.1));
    rows
}

struct AppState {
    store: gio::ListStore,
    overlay: adw::ToastOverlay,
    monitor: RefCell<Option<gio::FileMonitor>>,
    /// Was die Liste anzeigt: `confirmed_items` plus alle noch nicht
    /// gespeicherten Änderungen (siehe `rebuild_view`).
    cached_items: RefCell<Vec<TodoItem>>,
    /// Zuletzt gelesener Dateistand, fortgeschrieben um erfolgreich
    /// gespeicherte Änderungen bis zum nächsten Reload.
    confirmed_items: RefCell<Vec<TodoItem>>,
    last_fingerprint: RefCell<Option<String>>,
    /// Wartende Schreibaufträge, in Klick-Reihenfolge.
    write_queue: RefCell<VecDeque<WriteJob>>,
    /// Der Auftrag, der gerade im Hintergrund geschrieben wird.
    write_in_flight: RefCell<Option<WriteJob>>,
    /// Zählt fertige Schreibaufträge; ein Reload, der einen davon verpasst
    /// haben kann, wird verworfen.
    writes_completed: Cell<u64>,
    /// Hält die Anwendung am Leben, solange geschrieben wird.
    write_hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    journal: Rc<RefCell<data::Journal>>,
    /// Marker neuer Aufgaben, die beim Speichern ausgetauscht werden mussten.
    marker_renames: RefCell<HashMap<String, String>>,
    sort_mode: RefCell<SortMode>,
    window: glib::WeakRef<adw::ApplicationWindow>,
    preferences: RefCell<Preferences>,
    search_term: RefCell<String>,
    list_view: RefCell<Option<gtk::ListView>>,
    scrolled_window: RefCell<Option<gtk::ScrolledWindow>>,
    recently_updated: RefCell<Option<String>>,
    notified_items: RefCell<HashSet<String>>,
    /// Mehrfachauswahl-Modus (Issue #8): Klicks selektieren statt zu bearbeiten.
    selection_mode: Cell<bool>,
    /// Kompaktmodus (Issue #12): schmale Fenster (Linux-Smartphones) zeigen
    /// die Schnellaktionen der Zeilen in einem Überlaufmenü.
    compact: Cell<bool>,
    /// Auswahl per Marker — line_index verschiebt sich bei jedem Reload.
    selected_markers: RefCell<HashSet<String>>,
    /// Stand von `RowContext` beim letzten `apply_entries`.
    row_context: RefCell<Option<RowContext>>,
    selection_bar: RefCell<Option<gtk::Revealer>>,
    selection_count_label: RefCell<Option<gtk::Label>>,
    selection_toggle: RefCell<Option<gtk::ToggleButton>>,
    /// Filter-Knopf in der Kopfzeile; sein Label zeigt die Zahl aktiver Filter.
    filter_button: RefCell<Option<gtk::MenuButton>>,
    /// Pages "myday" / "all" behind the view switcher (header and phone bar).
    view_stack: RefCell<Option<adw::ViewStack>>,
    /// Header in its narrow form (switcher at the bottom, Select/Reload in
    /// the menu); true below ~640 sp, also when `compact` is true.
    narrow_header: Cell<bool>,
    _debug_mode: bool,
}

impl AppState {
    fn new(window: &adw::ApplicationWindow, overlay: &adw::ToastOverlay, store: &gio::ListStore, debug_mode: bool) -> Self {
        let current_at_start = data::todo_path();
        let mut prefs = load_preferences();
        let sort_mode = prefs
            .sort_mode
            .as_deref()
            .map(SortMode::from_key)
            .unwrap_or(SortMode::Topic);
        prefs.sort_mode = Some(sort_mode.as_key().to_string());

        let default_path = data::default_todo_path();
        
        if !current_at_start.as_os_str().is_empty() && current_at_start != default_path {
            // Command line argument was used
            prefs.db_path = Some(current_at_start.to_string_lossy().into_owned());
        } else if let Some(db_path) = prefs.db_path.clone() {
            // No command line argument, use saved preference
            data::set_todo_path(PathBuf::from(db_path));
        } else if !current_at_start.as_os_str().is_empty() {
            // No command line and no preference, use default
            prefs.db_path = Some(current_at_start.to_string_lossy().into_owned());
        }

        Self {
            store: store.clone(),
            overlay: overlay.clone(),
            monitor: RefCell::new(None),
            cached_items: RefCell::new(Vec::new()),
            sort_mode: RefCell::new(sort_mode),
            window: window.downgrade(),
            preferences: RefCell::new(prefs),
            search_term: RefCell::new(String::new()),
            list_view: RefCell::new(None),
            scrolled_window: RefCell::new(None),
            _debug_mode: debug_mode,
            recently_updated: RefCell::new(None),
            notified_items: RefCell::new(HashSet::new()),
            selection_mode: Cell::new(false),
            compact: Cell::new(false),
            selected_markers: RefCell::new(HashSet::new()),
            row_context: RefCell::new(None),
            selection_bar: RefCell::new(None),
            selection_count_label: RefCell::new(None),
            selection_toggle: RefCell::new(None),
            filter_button: RefCell::new(None),
            view_stack: RefCell::new(None),
            narrow_header: Cell::new(false),
            last_fingerprint: RefCell::new(None),
            confirmed_items: RefCell::new(Vec::new()),
            write_queue: RefCell::new(VecDeque::new()),
            write_in_flight: RefCell::new(None),
            writes_completed: Cell::new(0),
            write_hold: RefCell::new(None),
            journal: JOURNAL.with(Rc::clone),
            marker_renames: RefCell::new(HashMap::new()),
        }
    }

    fn collect_existing_titles(&self) -> Vec<String> {
        use std::collections::HashMap;
        let items = self.cached_items.borrow();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for item in items.iter() {
            let t = item.title.trim();
            if !t.is_empty() {
                *counts.entry(t.to_string()).or_insert(0) += 1;
            }
        }
        let mut titles: Vec<(String, usize)> = counts.into_iter().collect();
        titles.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        titles.into_iter().map(|(t, _)| t).collect()
    }

    fn title_autocomplete_enabled(&self) -> bool {
        self.preferences.borrow().title_autocomplete_enabled
    }

    fn collect_existing_tags(&self) -> (Vec<String>, Vec<String>) {
        let (canon_projects, canon_contexts) = self.canonical_tag_maps();
        let items = self.cached_items.borrow();

        // Count project frequencies (case-insensitive: variants aggregate)
        let mut project_counts: HashMap<String, usize> = HashMap::new();
        for item in items.iter() {
            for project in &item.projects {
                *project_counts.entry(project.to_lowercase()).or_insert(0) += 1;
            }
        }

        // Count context frequencies (case-insensitive: variants aggregate)
        let mut context_counts: HashMap<String, usize> = HashMap::new();
        for item in items.iter() {
            for context in &item.contexts {
                *context_counts.entry(context.to_lowercase()).or_insert(0) += 1;
            }
        }

        // Sort by frequency (descending) and take top 10, shown in the most
        // frequently used casing
        let mut projects: Vec<_> = project_counts.into_iter().collect();
        projects.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let projects: Vec<String> = projects
            .into_iter()
            .take(10)
            .map(|(k, _)| canonicalize_token(&canon_projects, &k))
            .collect();

        let mut contexts: Vec<_> = context_counts.into_iter().collect();
        contexts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let contexts: Vec<String> = contexts
            .into_iter()
            .take(10)
            .map(|(k, _)| canonicalize_token(&canon_contexts, &k))
            .collect();

        (projects, contexts)
    }

    fn store(&self) -> gio::ListStore {
        self.store.clone()
    }

    fn sort_mode(&self) -> SortMode {
        *self.sort_mode.borrow()
    }

    fn show_completed(&self) -> bool {
        self.preferences.borrow().show_done
    }

    fn filter(&self) -> TodoFilter {
        self.preferences.borrow().effective_filter()
    }

    fn myday_view(&self) -> bool {
        self.preferences.borrow().myday_view
    }

    fn skip_delete_confirmation(&self) -> bool {
        self.preferences.borrow().skip_delete_confirmation
    }

    fn mark_recently_updated(self: &Rc<Self>, marker: String) {
        {
            let mut slot = self.recently_updated.borrow_mut();
            *slot = if marker.is_empty() { None } else { Some(marker.clone()) };
        }

        self.repopulate_store();

        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(2, move || {
            if let Some(state) = weak.upgrade() {
                let should_clear = {
                    let slot = state.recently_updated.borrow();
                    slot.as_deref() == Some(marker.as_str())
                };
                if should_clear {
                    *state.recently_updated.borrow_mut() = None;
                    state.repopulate_store();
                }
            }

            glib::ControlFlow::Break
        });
    }

    /// Synchron neu laden — nur dort, wo ohnehin gewartet werden muss (Start,
    /// Wechsel der Datenbank). Alles andere nutzt `reload_async`.
    fn reload(&self) -> Result<()> {
        let (items, fingerprint) = data::load_todos_with_fingerprint()?;
        self.adopt_loaded(items, fingerprint);
        Ok(())
    }

    /// Frisch gelesenen Dateistand übernehmen. Noch nicht gespeicherte
    /// Änderungen bleiben darüber sichtbar.
    fn adopt_loaded(&self, items: Vec<TodoItem>, fingerprint: String) {
        *self.confirmed_items.borrow_mut() = items;
        *self.last_fingerprint.borrow_mut() = Some(fingerprint);
        self.rebuild_view();
    }

    /// Anzeige = bestätigter Dateistand + alle Änderungen, die noch in der
    /// Schreibwarteschlange stehen oder gerade gespeichert werden.
    fn rebuild_view(&self) {
        let mut items = self.confirmed_items.borrow().clone();
        let in_flight = self.write_in_flight.borrow();
        let queue = self.write_queue.borrow();
        for job in in_flight.iter().chain(queue.iter()) {
            if let WriteJob::Op { op, .. } = job {
                apply_optimistic(&mut items, op);
            }
        }
        *self.cached_items.borrow_mut() = items;
        drop(in_flight);
        drop(queue);
        self.repopulate_store();
    }

    /// Die Datei im Hintergrund lesen, ohne das Fenster zu blockieren.
    ///
    /// `Ok(false)`: Während des Lesens wurde ein eigener Schreibvorgang fertig,
    /// das Ergebnis kann ihn also noch nicht enthalten und wird verworfen —
    /// sonst flackerte die gerade gemachte Änderung kurz weg. Nach dem letzten
    /// Schreibvorgang wird ohnehin neu geladen.
    async fn reload_async(&self) -> Result<bool> {
        let completed = self.writes_completed.get();
        let (items, fingerprint) = gio::spawn_blocking(data::load_todos_with_fingerprint)
            .await
            .map_err(|_| anyhow!("reload thread panicked"))??;
        if self.writes_completed.get() != completed {
            return Ok(false);
        }
        self.adopt_loaded(items, fingerprint);
        Ok(true)
    }

    /// `reload_async` ohne Rückmeldung an den Aufrufer; Fehler als Toast.
    fn refresh_in_background(self: &Rc<Self>) {
        let state = Rc::clone(self);
        glib::spawn_future_local(async move {
            if let Err(err) = state.reload_async().await {
                state.show_error(&t("Could not reload To-dos: {}").replace("{}", &err.to_string()));
            }
        });
    }

    /// Liefert `true`, wenn sich die Datenbank geändert hat und neu
    /// geladen wurde (Aufrufer wärmt dann den Embedding-Index nach).
    ///
    /// Solange eigene Schreibvorgänge laufen, wird nicht nachgesehen: die
    /// ändern den Fingerprint ja gerade selbst, und danach lädt die
    /// Warteschlange ohnehin neu.
    async fn check_for_updates(&self) -> Result<bool> {
        if self.writes_pending() {
            return Ok(false);
        }
        let current_fp = gio::spawn_blocking(data::get_fingerprint)
            .await
            .map_err(|_| anyhow!("fingerprint thread panicked"))??;
        if self.last_fingerprint.borrow().as_deref() == Some(current_fp.as_str()) {
            return Ok(false);
        }
        self.reload_async().await
    }

    fn writes_pending(&self) -> bool {
        self.write_in_flight.borrow().is_some() || !self.write_queue.borrow().is_empty()
    }

    /// Änderung sofort anzeigen und im Hintergrund speichern.
    ///
    /// Vorher wurde jede Aktion im Hauptthread gespeichert und danach neu
    /// geladen — bei WebDAV drei bis vier Netzwerkrunden, in denen das Fenster
    /// stand. Jetzt landet die Änderung zuerst im Journal (damit sie Beenden,
    /// Absturz oder Abmelden übersteht), dann in der Anzeige, und wird danach
    /// der Reihe nach geschrieben.
    fn submit(self: &Rc<Self>, mut op: data::PendingOp) {
        for (from, to) in self.marker_renames.borrow().iter() {
            op.rename_marker(from, to);
        }
        let backend = data::backend_identity(&data::get_backend_config());
        let id = match self.journal.borrow_mut().push(&backend, op.clone()) {
            Ok(id) => Some(id),
            Err(err) => {
                // Speichern geht trotzdem; nur ein Absturz davor wäre nicht abgesichert.
                eprintln!("Could not record pending write: {err:#}");
                None
            }
        };
        self.enqueue(WriteJob::Op {
            id,
            op,
            mode: data::ApplyMode::Live,
        });
        self.rebuild_view();
    }

    fn enqueue(self: &Rc<Self>, job: WriteJob) {
        self.write_queue.borrow_mut().push_back(job);
        self.hold_app();
        self.run_next_write();
    }

    /// Die Anwendung am Leben halten, bis alles gespeichert ist — auch wenn
    /// das Fenster inzwischen geschlossen wurde. `run_next_write` gibt sie
    /// wieder frei, sobald die Warteschlange leer ist.
    fn hold_app(&self) {
        if self.write_hold.borrow().is_none()
            && let Some(app) = self.window.upgrade().and_then(|w| w.application())
        {
            *self.write_hold.borrow_mut() = Some(app.hold());
        }
    }

    /// Nicht gespeicherte Änderungen aus einer früheren Sitzung nachholen
    /// (App beendet, abgestürzt oder abgemeldet, bevor alles geschrieben war).
    /// Nur einmal pro Prozess: ein zweites Fenster teilt sich das Journal.
    fn replay_journal(self: &Rc<Self>) {
        if JOURNAL_REPLAYED.with(|done| done.replace(true)) {
            return;
        }
        let backend = data::backend_identity(&data::get_backend_config());
        let leftovers = self.journal.borrow().leftovers(&backend);
        if leftovers.is_empty() {
            return;
        }
        let mut dropped = 0;
        for entry in leftovers {
            match entry.op.for_replay() {
                Some(op) => self.write_queue.borrow_mut().push_back(WriteJob::Op {
                    id: Some(entry.id),
                    op,
                    mode: data::ApplyMode::Replay,
                }),
                None => {
                    dropped += 1;
                    self.forget_journal_entry(Some(entry.id));
                }
            }
        }
        let queued = self.write_queue.borrow().len();
        if queued > 0 {
            self.show_info(
                &t("Saving {} changes from the last session").replace("{}", &queued.to_string()),
            );
            self.hold_app();
            self.run_next_write();
            self.rebuild_view();
        }
        if dropped > 0 {
            self.show_error(
                &t("{} changes from the last session could not be restored")
                    .replace("{}", &dropped.to_string()),
            );
        }
    }

    /// Den nächsten Schreibvorgang starten. Immer nur einer zur Zeit, in der
    /// Reihenfolge der Klicks — jeder liest die Datei frisch und wendet seine
    /// Änderung darauf an.
    fn run_next_write(self: &Rc<Self>) {
        if self.write_in_flight.borrow().is_some() {
            return;
        }
        let Some(job) = self.write_queue.borrow_mut().pop_front() else {
            // Alles gespeichert: Anwendung freigeben (sie darf jetzt enden)
            // und den echten Dateistand holen, etwa die nächste Instanz einer
            // wiederkehrenden Aufgabe.
            self.write_hold.borrow_mut().take();
            if self.window.upgrade().is_some() {
                self.refresh_in_background();
            }
            return;
        };
        *self.write_in_flight.borrow_mut() = Some(job.clone());
        let state = Rc::clone(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || job.run()).await;
            let job = state
                .write_in_flight
                .borrow_mut()
                .take()
                .expect("write in flight");
            state.writes_completed.set(state.writes_completed.get() + 1);
            let result = result.unwrap_or_else(|_| job.failed(anyhow!("write thread panicked")));
            state.finish_write(job, result);
            state.run_next_write();
        });
    }

    fn finish_write(self: &Rc<Self>, job: WriteJob, result: WriteResult) {
        match (job, result) {
            (WriteJob::Op { id, op, .. }, WriteResult::Op(Ok(stored))) => {
                self.forget_journal_entry(id);
                // Bis zum nächsten Reload gilt die Änderung als Dateistand.
                apply_optimistic(&mut self.confirmed_items.borrow_mut(), &op);
                if let data::PendingOp::Add { marker, .. } = &op
                    && let Some(stored) = stored
                    && &stored != marker
                {
                    self.rename_marker(marker, &stored);
                }
            }
            (WriteJob::Op { id, .. }, WriteResult::Op(Err(err))) => {
                if self.window.upgrade().is_none() {
                    // Das Fenster ist zu, niemand sieht eine Meldung. Im
                    // Journal lassen: der nächste Start versucht es erneut
                    // und meldet dann, falls es wieder scheitert.
                    eprintln!("Could not save change: {err:#}");
                    return;
                }
                self.forget_journal_entry(id);
                // Ohne diese Änderung neu aufbauen, damit nichts angezeigt
                // bleibt, was nie gespeichert wurde.
                self.rebuild_view();
                if !self.handle_conflict(&err) {
                    self.show_error(&t("Could not update entry: {}").replace("{}", &err.to_string()));
                }
            }
            (WriteJob::Undo, WriteResult::Undo(result)) => match result {
                Ok(Some(desc)) => self.show_info(&t("Undone: {}").replace("{}", &desc)),
                Ok(None) => self.show_info(&t("Nothing to undo")),
                Err(err) => {
                    if !self.handle_conflict(&err) {
                        self.show_error(&err.to_string());
                    }
                }
            },
            (WriteJob::Overwrite(_), WriteResult::Overwrite(Err(err))) => {
                self.show_error(&t("Could not update entry: {}").replace("{}", &err.to_string()));
            }
            _ => {}
        }
    }

    fn forget_journal_entry(&self, id: Option<u64>) {
        if let Some(id) = id
            && let Err(err) = self.journal.borrow_mut().remove(id)
        {
            eprintln!("Could not update pending-write journal: {err:#}");
        }
    }

    /// Eine neue Aufgabe hat in der Datei einen anderen Marker bekommen, weil
    /// ein anderes Gerät ihren schon vergeben hatte. Alles, was danach an ihr
    /// geändert wird, muss dem neuen Marker folgen.
    fn rename_marker(&self, from: &str, to: &str) {
        self.marker_renames
            .borrow_mut()
            .insert(from.to_string(), to.to_string());
        let mut journal = self.journal.borrow_mut();
        for job in self.write_queue.borrow_mut().iter_mut() {
            if let WriteJob::Op { id, op, .. } = job {
                op.rename_marker(from, to);
                if let Some(id) = id
                    && let Err(err) = journal.replace(*id, op.clone())
                {
                    eprintln!("Could not update pending-write journal: {err:#}");
                }
            }
        }
        drop(journal);
        for item in self.confirmed_items.borrow_mut().iter_mut() {
            if item.key.marker.as_deref() == Some(from) {
                item.key.marker = Some(to.to_string());
            }
        }
        self.rebuild_view();
    }

    fn toggle_item(self: &Rc<Self>, todo: &TodoItem, done: bool) {
        // toggle_todos erledigt auch den Sonderfall wiederkehrender Aufgaben
        // (überfällige erst auf heute setzen, nächste Instanz anlegen) — in
        // einem einzigen Schreibvorgang statt zweien.
        self.submit(data::PendingOp::SetDone {
            keys: vec![todo.key.clone()],
            done,
        });
        let message = if done {
            format!("Erledigt: {}", todo.title)
        } else {
            format!("Reaktiviert: {}", todo.title)
        };
        self.show_undo_toast(&message);
    }

    fn toggle_myday(self: &Rc<Self>, todo: &TodoItem) {
        let today = Local::now().date_naive();
        let currently_in = todo.myday == Some(today);
        self.submit(data::PendingOp::SetMyday {
            key: todo.key.clone(),
            on: !currently_in,
        });
        let message = if currently_in {
            t("Remove from My Day")
        } else {
            t("Add to My Day")
        };
        self.show_undo_toast(&format!("{message}: {}", todo.title));
    }

    /// Fälligkeit setzen; das Ziel wird beim Klick festgenagelt, nicht beim
    /// Anwenden: ein zweiter Druck auf "Morgen"/"Nächstes Wochenende" geht
    /// eine Stufe weiter, ein dritter springt zurück, und die eingereihte
    /// Operation ergibt dasselbe Datum, egal wie oft Anzeige oder Journal
    /// sie noch einmal anwenden.
    fn set_due(self: &Rc<Self>, todo: &TodoItem, target: data::DueTarget) {
        let target = data::resolve_target(target, todo.due);
        let due = data::due_for_target(target, todo.due);
        let label = match target {
            data::DueTarget::Today => "Fällig heute ({})",
            data::DueTarget::Tomorrow => "Fällig morgen ({})",
            data::DueTarget::DayAfterTomorrow => "Fällig übermorgen ({})",
            data::DueTarget::Weekend => "Fällig am Wochenende ({})",
            data::DueTarget::WeekendAfterNext => "Fällig am übernächsten Wochenende ({})",
            data::DueTarget::InAWeek => "Fällig in einer Woche ({})",
            data::DueTarget::Sometime => "Fällig irgendwann ({})",
        };
        self.submit(data::PendingOp::SetDue {
            keys: vec![todo.key.clone()],
            target,
        });
        self.show_undo_toast(&label.replace("{}", &due.format("%Y-%m-%dT%H:%M").to_string()));
    }

    fn set_due_today(self: &Rc<Self>, todo: &TodoItem) {
        self.set_due(todo, data::DueTarget::Today);
    }

    fn set_due_tomorrow(self: &Rc<Self>, todo: &TodoItem) {
        self.set_due(todo, data::DueTarget::Tomorrow);
    }

    fn set_due_weekend(self: &Rc<Self>, todo: &TodoItem) {
        self.set_due(todo, data::DueTarget::Weekend);
    }

    fn set_due_next_week(self: &Rc<Self>, todo: &TodoItem) {
        self.set_due(todo, data::DueTarget::InAWeek);
    }

    fn set_due_sometimes(self: &Rc<Self>, todo: &TodoItem) {
        self.set_due(todo, data::DueTarget::Sometime);
    }

    /// Tastenkürzel-Fenster (GtkShortcutsWindow), gruppiert nach Bereich.
    /// Mit gtk4 v4_12 gibt es noch keine programmatische Add-API
    /// (`add_section` kam erst mit 4.14), daher Aufbau über Builder-XML.
    /// Opens a prefilled GitHub issue in the browser; nothing is sent
    /// automatically.
    fn show_feedback_dialog(self: &Rc<Self>) {
        let Some(parent) = self.window.upgrade() else {
            self.show_error(&t("No window available"));
            return;
        };

        let dialog = AlertDialog::builder().modal(true).build();
        dialog.set_message(&t("Send Feedback"));
        dialog.set_detail(&t(
            "Report a problem or suggest an idea on GitHub. \
             Version and system details are filled in; nothing is sent until you send it yourself.",
        ));
        dialog.set_buttons(&["GitHub", &t("Cancel")]);
        dialog.set_cancel_button(1);
        dialog.choose(Some(&parent), gio::Cancellable::NONE, |result| {
            if let Ok(0) = result {
                launch_uri(&feedback::github_url(&feedback_system_info()));
            }
        });
    }

    fn show_shortcuts_window(self: &Rc<Self>) {
        let Some(parent) = self.window.upgrade() else {
            self.show_error(&t("No window available"));
            return;
        };

        fn shortcut(title: &str, accel: &str) -> String {
            format!(
                concat!(
                    "<child><object class=\"GtkShortcutsShortcut\">",
                    "<property name=\"title\">{}</property>",
                    "<property name=\"accelerator\">{}</property>",
                    "</object></child>"
                ),
                xml_escape(title),
                xml_escape(accel),
            )
        }
        fn group(title: &str, shortcuts: &[String]) -> String {
            format!(
                concat!(
                    "<child><object class=\"GtkShortcutsGroup\">",
                    "<property name=\"title\">{}</property>{}",
                    "</object></child>"
                ),
                xml_escape(title),
                shortcuts.concat(),
            )
        }

        let groups = [
            group(&t("General"), &[
                shortcut(&t("Show help"), "question F1"),
                shortcut(&t("New task"), "<Control>n"),
                shortcut(&t("Search"), "<Control>f"),
                shortcut(&t("Open settings"), "<Control>comma"),
                shortcut(&t("Reload"), "<Control>r"),
                shortcut(&t("Undo last action"), "<Control>z"),
                shortcut(&t("Close search/dialog"), "Escape"),
                shortcut(&t("Quit"), "<Control>q"),
            ]),
            group(&t("Task list"), &[
                shortcut(&t("Navigate"), "Up Down"),
                shortcut(&t("Toggle done"), "space"),
                shortcut(&t("Edit"), "Return"),
                shortcut(&t("Delete selected task"), "Delete"),
                shortcut(&t("In the planning picker: add to My Day"), "space"),
            ]),
            group(&t("Set due date"), &[
                shortcut(&t("Due today"), "h"),
                shortcut(&t("Due tomorrow"), "m"),
                shortcut(&t("Due this weekend"), "w"),
                shortcut(&t("Due next week"), "l"),
                shortcut(&t("Due sometimes"), "s"),
            ]),
            group(&t("Multi-selection"), &[
                shortcut(&t("Toggle selection"), "space"),
            ]),
        ];

        let xml = format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                "<interface><object class=\"GtkShortcutsWindow\" id=\"shortcuts_window\">",
                "<property name=\"modal\">true</property>",
                "<child><object class=\"GtkShortcutsSection\">{}</object></child>",
                "</object></interface>"
            ),
            groups.concat(),
        );

        let builder = gtk::Builder::from_string(&xml);
        let Some(window) = builder.object::<gtk::ShortcutsWindow>("shortcuts_window") else {
            self.show_error(&t("No window available"));
            return;
        };
        window.set_transient_for(Some(&parent));
        window.present();
    }

    fn show_settings_dialog(self: &Rc<Self>) {
        let Some(parent) = self.window.upgrade() else {
            self.show_error(&t("No window available"));
            return;
        };

        let dialog = adw::PreferencesWindow::builder()
            .title(t("Settings"))
            .transient_for(&parent)
            .modal(true)
            .default_width(480)
            .build();

        // --- General Page ---
        let general_page = adw::PreferencesPage::builder()
            .title(t("General"))
            .icon_name("preferences-system-symbolic")
            .build();
        dialog.add(&general_page);

        // --- Storage Group ---
        let storage_group = adw::PreferencesGroup::builder()
            .title(t("Storage"))
            .build();
        general_page.add(&storage_group);

        // The Markdown file. Sync it with the Nextcloud desktop client,
        // Syncthing or anything else that keeps a folder in sync.
        let current_db_path = self.preferences.borrow().db_path.clone().unwrap_or_default();
        let db_subtitle = if current_db_path.is_empty() { t("Select file…") } else { current_db_path.clone() };
        let db_row = adw::ActionRow::builder()
            .title(t("Database file"))
            .subtitle(&db_subtitle)
            .build();

        // "Select existing file" button
        let select_btn = gtk::Button::builder()
            .icon_name("document-open-symbolic")
            .tooltip_text(t("Select file…"))
            .valign(gtk::Align::Center)
            .build();
        select_btn.add_css_class("flat");
        db_row.add_suffix(&select_btn);

        // "Create new file" button
        let new_btn = gtk::Button::builder()
            .icon_name("document-new-symbolic")
            .tooltip_text(t("Create new file"))
            .valign(gtk::Align::Center)
            .build();
        new_btn.add_css_class("flat");
        db_row.add_suffix(&new_btn);

        storage_group.add(&db_row);

        // Connect "Select file" button – opens a file chooser dialog
        let fd_parent = dialog.clone();
        let state_select = Rc::clone(self);
        let db_row_select = db_row.clone();
        select_btn.connect_clicked(move |_| {
            let fd = gtk::FileDialog::builder()
                .title(t("Database file"))
                .build();
            let state = Rc::clone(&state_select);
            let row = db_row_select.clone();
            fd.open(Some(&fd_parent), gio::Cancellable::NONE, move |result| {
                if let Ok(file) = result
                    && let Some(path) = file.path() {
                        if !path.exists() {
                            state.show_error(&t("File does not exist"));
                            return;
                        }
                        if data::todo_path() == path {
                            state.show_info(&t("This file is already active"));
                            return;
                        }
                        data::set_todo_path(path.clone());
                        data::set_backend_config(data::BackendConfig::Local(path.clone()));
                        {
                            let mut p = state.preferences.borrow_mut();
                            p.db_path = Some(path.to_string_lossy().into_owned());
                        }
                        state.persist_preferences();
                        row.set_subtitle(&path.to_string_lossy());
                        if let Err(e) = state.reload() {
                            state.show_error(&t("Could not load data: {}").replace("{}", &e.to_string()));
                        } else {
                            state.show_info(&t("Using {}").replace("{}", &path.to_string_lossy()));
                        }
                    }
            });
        });

        // Connect "New file" button – opens a save dialog
        let fd_parent2 = dialog.clone();
        let state_new = Rc::clone(self);
        let db_row_new = db_row.clone();
        new_btn.connect_clicked(move |_| {
            let fd = gtk::FileDialog::builder()
                .title(t("Create new file"))
                .initial_name("todos.md")
                .build();
            let state = Rc::clone(&state_new);
            let row = db_row_new.clone();
            fd.save(Some(&fd_parent2), gio::Cancellable::NONE, move |result| {
                if let Ok(file) = result
                    && let Some(path) = file.path() {
                        if !path.exists()
                            && std::fs::write(&path, "").is_err() {
                                state.show_error(&t("Could not write {}").replace("{}", &path.display().to_string()));
                                return;
                            }
                        data::set_todo_path(path.clone());
                        data::set_backend_config(data::BackendConfig::Local(path.clone()));
                        {
                            let mut p = state.preferences.borrow_mut();
                            p.db_path = Some(path.to_string_lossy().into_owned());
                        }
                        state.persist_preferences();
                        row.set_subtitle(&path.to_string_lossy());
                        if let Err(e) = state.reload() {
                            state.show_error(&t("Could not load data: {}").replace("{}", &e.to_string()));
                        } else {
                            state.show_info(&t("Using {}").replace("{}", &path.to_string_lossy()));
                        }
                    }
            });
        });

        let general_group = adw::PreferencesGroup::builder()
            .title(t("General"))
            .build();
        general_page.add(&general_group);

        let show_done_row = adw::SwitchRow::builder()
            .title(t("Show completed tasks"))
            .active(self.show_completed())
            .build();
        show_done_row.add_prefix(&gtk::Image::from_icon_name("view-list-symbolic"));
        let state_done = Rc::clone(self);
        show_done_row.connect_active_notify(move |row| {
            state_done.set_show_completed(row.is_active());
        });
        general_group.add(&show_done_row);

        let delete_confirm_row = adw::SwitchRow::builder()
            .title(t("Delete without confirmation"))
            .subtitle(t("Skip the delete dialog and remove entries immediately."))
            .active(self.skip_delete_confirmation())
            .build();
        delete_confirm_row.add_prefix(&gtk::Image::from_icon_name("user-trash-symbolic"));
        let state_delete_pref = Rc::clone(self);
        delete_confirm_row.connect_active_notify(move |row| {
            state_delete_pref.set_skip_delete_confirmation(row.is_active());
        });
        general_group.add(&delete_confirm_row);

        let title_autocomplete_row = adw::SwitchRow::builder()
            .title(t("Title autocomplete"))
            .subtitle(t("Suggest existing task titles while typing."))
            .active(self.title_autocomplete_enabled())
            .build();
        title_autocomplete_row.add_prefix(&gtk::Image::from_icon_name("edit-find-symbolic"));
        let state_title_ac = Rc::clone(self);
        title_autocomplete_row.connect_active_notify(move |row| {
            state_title_ac.set_title_autocomplete_enabled(row.is_active());
        });
        general_group.add(&title_autocomplete_row);

        // Reminders
        let enable_reminders_row = adw::SwitchRow::builder()
            .title(t("Enable reminders"))
            .active(self.preferences.borrow().enable_reminders)
            .build();
        enable_reminders_row.add_prefix(&gtk::Image::from_icon_name("alarm-symbolic"));
        let state_reminders = Rc::clone(self);
        enable_reminders_row.connect_active_notify(move |row| {
            let mut prefs = state_reminders.preferences.borrow_mut();
            prefs.enable_reminders = row.is_active();
            let _ = write_preferences(&prefs);
        });
        general_group.add(&enable_reminders_row);

        let remind_minutes_row = adw::ActionRow::builder()
            .title(t("Reminder window (minutes)"))
            .build();
        let remind_spin = gtk::SpinButton::with_range(5.0, 120.0, 5.0);
        remind_spin.set_value(self.preferences.borrow().remind_before_minutes as f64);
        remind_spin.set_width_chars(4);
        let state_remind_min = Rc::clone(self);
        remind_spin.connect_value_changed(move |spin| {
            let mins = spin.value().round() as i64;
            let mut prefs = state_remind_min.preferences.borrow_mut();
            prefs.remind_before_minutes = mins;
            let _ = write_preferences(&prefs);
        });
        remind_minutes_row.add_suffix(&remind_spin);
        remind_minutes_row.set_activatable_widget(Some(&remind_spin));
        general_group.add(&remind_minutes_row);

        // --- Project colors ---
        let projects: Vec<String> = {
            let (canon_projects, _) = self.canonical_tag_maps();
            let mut seen: HashMap<String, String> = HashMap::new();
            for item in self.cached_items.borrow().iter() {
                for project in item.projects.iter().filter(|p| !p.is_empty()) {
                    seen.entry(colors::project_key(project))
                        .or_insert_with(|| canonicalize_token(&canon_projects, project));
                }
            }
            seen.into_values().collect()
        };
        if !projects.is_empty() {
            let colors_group = adw::PreferencesGroup::builder()
                .title(t("Project colors"))
                .description(t("Every project gets a color automatically. Pick one to change it."))
                .build();
            general_page.add(&colors_group);

            let mut projects = projects;
            projects.sort_by_key(|p| p.to_lowercase());
            for project in projects {
                let auto = colors::default_color_index(&project);
                let mut labels = vec![t("Automatic ({})").replace("{}", &t(colors::PALETTE[auto].name))];
                labels.extend(colors::PALETTE.iter().map(|c| t(c.name)));
                let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                let model = gtk::StringList::new(&label_refs);

                let key = colors::project_key(&project);
                let pinned = self
                    .preferences
                    .borrow()
                    .project_colors
                    .get(&key)
                    .and_then(|k| colors::index_for_key(k));
                let row = adw::ComboRow::builder()
                    .title(&project)
                    .model(&model)
                    .selected(pinned.map(|i| i as u32 + 1).unwrap_or(0))
                    .build();
                let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                dot.set_valign(gtk::Align::Center);
                dot.add_css_class("color-dot");
                dot.add_css_class(&format!(
                    "project-color-{}",
                    colors::PALETTE[pinned.unwrap_or(auto)].key
                ));
                row.add_prefix(&dot);

                let state_color = Rc::clone(self);
                row.connect_selected_notify(move |row| {
                    let index = match row.selected() {
                        0 => None,
                        n => Some(n as usize - 1),
                    };
                    let shown = colors::PALETTE[index.unwrap_or(auto)].key;
                    set_project_bar(&dot, &format!("project-color-{}", shown));
                    {
                        let mut prefs = state_color.preferences.borrow_mut();
                        match index {
                            Some(i) => {
                                prefs.project_colors.insert(key.clone(), colors::PALETTE[i].key.to_string());
                            }
                            None => {
                                prefs.project_colors.remove(&key);
                            }
                        }
                    }
                    state_color.persist_preferences();
                    state_color.repopulate_store();
                });
                colors_group.add(&row);
            }
        }

        dialog.present();
    }

    fn set_show_completed(&self, show: bool) {
        {
            let mut prefs = self.preferences.borrow_mut();
            if prefs.show_done == show {
                return;
            }
            prefs.show_done = show;
        }

        self.persist_preferences();
        self.repopulate_store();
    }

    fn set_filter(&self, filter: TodoFilter) {
        {
            let mut prefs = self.preferences.borrow_mut();
            if prefs.effective_filter() == filter && prefs.filter.is_some() {
                return;
            }
            prefs.set_filter(filter);
        }

        self.persist_preferences();
        self.update_filter_button();
        self.repopulate_store();
    }

    /// Change the filter through a closure on a copy of the current one.
    fn update_filter(&self, change: impl FnOnce(&mut TodoFilter)) {
        let mut filter = self.filter();
        change(&mut filter);
        self.set_filter(filter);
    }

    fn update_filter_button(&self) {
        let Some(button) = self.filter_button.borrow().clone() else {
            return;
        };
        let count = self.filter().active_count();
        if count == 0 {
            button.set_tooltip_text(Some(&t("Sort and filter")));
            button.remove_css_class("filter-active");
        } else {
            button.set_tooltip_text(Some(&format!(
                "{} · {}",
                t("Sort and filter"),
                t("Filter ({})").replace("{}", &count.to_string())
            )));
            button.add_css_class("filter-active");
        }
    }

    /// Projects and places of the open tasks, in their most used casing,
    /// alphabetically — the choices in the filter popover. Tags that are
    /// in the filter stay listed even when no open task carries them.
    fn filter_tag_choices(&self) -> (Vec<String>, Vec<String>) {
        let (canon_projects, canon_contexts) = self.canonical_tag_maps();
        let items = self.cached_items.borrow();
        let filter = self.filter();
        fn collect<'a>(
            tags: impl Iterator<Item = &'a String>,
            kept: &'a [String],
            canon: &HashMap<String, String>,
        ) -> Vec<String> {
            let mut seen: HashMap<String, String> = HashMap::new();
            for tag in tags.chain(kept.iter().filter(|k| !k.is_empty())) {
                seen.entry(tag.to_lowercase())
                    .or_insert_with(|| canonicalize_token(canon, tag));
            }
            let mut names: Vec<String> = seen.into_values().collect();
            names.sort_by_key(|n| n.to_lowercase());
            names
        }
        let open = || items.iter().filter(|i| !i.done);
        (
            collect(open().flat_map(|i| i.projects.iter()), &filter.projects, &canon_projects),
            collect(open().flat_map(|i| i.contexts.iter()), &filter.contexts, &canon_contexts),
        )
    }

    fn set_myday_view(&self, show: bool) {
        {
            let mut prefs = self.preferences.borrow_mut();
            if prefs.myday_view == show {
                return;
            }
            prefs.myday_view = show;
        }

        let stack = self.view_stack.borrow().clone();
        if let Some(stack) = stack {
            let name = if show { "myday" } else { "all" };
            if stack.visible_child_name().as_deref() != Some(name) {
                stack.set_visible_child_name(name);
            }
        }
        self.persist_preferences();
        self.repopulate_store();
    }

    fn set_skip_delete_confirmation(&self, skip: bool) {
        {
            let mut prefs = self.preferences.borrow_mut();
            if prefs.skip_delete_confirmation == skip {
                return;
            }
            prefs.skip_delete_confirmation = skip;
        }

        self.persist_preferences();
    }

    fn set_title_autocomplete_enabled(&self, enabled: bool) {
        {
            let mut prefs = self.preferences.borrow_mut();
            if prefs.title_autocomplete_enabled == enabled {
                return;
            }
            prefs.title_autocomplete_enabled = enabled;
        }
        self.persist_preferences();
    }

    fn handle_add_submission(self: &Rc<Self>, entry: &gtk::Entry) {
        let title_text = entry.text().trim().to_string();
        if title_text.is_empty() {
            self.show_error(&t("Title must not be empty"));
            return;
        }

        // In the "Mein Tag" view, new todos land directly in today's plan.
        let add_to_myday = self.myday_view();

        let (line, marker) = match data::title_line(&title_text, add_to_myday) {
            Ok(rendered) => rendered,
            Err(err) => {
                self.show_error(&t("Could not create To-do: {}").replace("{}", &err.to_string()));
                return;
            }
        };
        self.submit(data::PendingOp::Add {
            line,
            marker: marker.clone(),
        });

        entry.set_text("");
        self.show_info(&t("Task added"));
    }

    fn set_sort_mode(&self, mode: SortMode) {
        {
            let mut current = self.sort_mode.borrow_mut();
            if *current == mode {
                return;
            }
            *current = mode;
        }

        {
            let mut prefs = self.preferences.borrow_mut();
            prefs.sort_mode = Some(mode.as_key().to_string());
        }

        self.persist_preferences();

        self.repopulate_store();
    }

    /// "Mein Tag": oben die heute geplanten Aufgaben als flache Liste
    /// (erledigte bleiben durchgestrichen sichtbar, unter "Erledigt" ans Ende
    /// sortiert), darunter der Planungs-Picker mit fälligen Vorschlägen
    /// zuerst, je nach Sortiermodus nach Thema/Ort untergliedert.
    fn populate_myday_view(&self, out: &mut Vec<ListEntry>, items: Vec<TodoItem>, today: NaiveDate) {
        let mode = *self.sort_mode.borrow();
        let (canon_projects, canon_contexts) = self.canonical_tag_maps();

        let filter = self.filter();
        let (planned, rest): (Vec<TodoItem>, Vec<TodoItem>) =
            items.into_iter().partition(|todo| todo.myday == Some(today));
        // The filter applies to today's tasks too, e.g. "what can I do @Office".
        let (planned, hidden) = filter_planned(planned, &filter, today);

        if planned.is_empty() && hidden > 0 {
            out.push(ListEntry::Header(t("None of today's tasks match the filter.")));
        } else if planned.is_empty() {
            out.push(ListEntry::Header(t("Nothing planned yet — add tasks for today.")));
        } else {
            // Flache Liste ohne Themen-Header: aktive oben, erledigte darunter.
            let (active, done): (Vec<TodoItem>, Vec<TodoItem>) =
                planned.into_iter().partition(|todo| !todo.done);
            for item in active {
                out.push(ListEntry::Item(item));
            }
            if !done.is_empty() {
                out.push(ListEntry::Header(t("Completed")));
                for item in done {
                    out.push(ListEntry::Item(item));
                }
            }
            if hidden > 0 {
                out.push(ListEntry::Header(
                    t("{} more hidden by the filter").replace("{}", &hidden.to_string()),
                ));
            }
        }

        let (suggestions, other_open) = split_picker_candidates(rest, today, &filter);

        if suggestions.is_empty() && other_open.is_empty() {
            out.push(ListEntry::Header(if filter.is_active() {
                t("No tasks match the filter.")
            } else {
                t("No open tasks left to plan.")
            }));
            return;
        }

        // Innerhalb eines Picker-Abschnitts nach Thema/Ort untergliedern
        // (im Datums-Modus liefert group_label None → flache Liste).
        let mut append_picker_section = |title: String, mut items: Vec<TodoItem>| {
            if items.is_empty() {
                return;
            }
            out.push(ListEntry::Header(title));
            if mode != SortMode::Date {
                sort_items(&mut items, mode);
            }
            let mut last_group: Option<String> = None;
            for item in items {
                if let Some(label) =
                    self.group_label(mode, &item, &canon_projects, &canon_contexts)
                    && last_group.as_ref() != Some(&label) {
                        out.push(ListEntry::Header(label.clone()));
                        last_group = Some(label);
                    }
                out.push(ListEntry::PickerItem(item));
            }
        };

        append_picker_section(t("Suggestions (due)"), suggestions);
        append_picker_section(t("Other open tasks"), other_open);
    }

    fn repopulate_store(&self) {
        let mut selected_key = None;
        let mut scroll_pos = None;

        if let Some(scrolled) = self.scrolled_window.borrow().as_ref() {
            let adj = scrolled.vadjustment();
            scroll_pos = Some(adj.value());
        }

        if let Some(list_view) = self.list_view.borrow().as_ref()
            && let Some(model) = list_view.model()
                && let Ok(selection) = model.downcast::<gtk::SingleSelection>() {
                    let pos = selection.selected();
                    if pos != gtk::INVALID_LIST_POSITION
                        && let Some(obj) = self.store.item(pos)
                            && let Ok(boxed) = obj.downcast::<BoxedAnyObject>() {
                                let entry = boxed.borrow::<ListEntry>();
                                if let ListEntry::Item(todo) = &*entry {
                                    selected_key = Some(todo.key.clone());
                                }
                            }
                }

        let query = SearchQuery::parse(&self.search_term.borrow());
        let mut items = self.cached_items.borrow().clone();
        self.sort_items(&mut items);
        let mut out: Vec<ListEntry> = Vec::new();

        let include_done = self.show_completed();
        let filter = self.filter();
        let myday_only = self.myday_view();
        let today = Local::now().date_naive();

        if query.is_empty() {
            if myday_only {
                self.populate_myday_view(&mut out, items, today);
            } else {
                let mode = *self.sort_mode.borrow();
                let (canon_projects, canon_contexts) = self.canonical_tag_maps();
                let mut last_group: Option<String> = None;
                for item in items.into_iter().filter(|todo| {
                    (include_done || !todo.done) && filter.matches(todo, today)
                }) {
                    if let Some(label) =
                        self.group_label(mode, &item, &canon_projects, &canon_contexts)
                        && last_group.as_ref() != Some(&label) {
                            out.push(ListEntry::Header(label.clone()));
                            last_group = Some(label);
                        }
                    out.push(ListEntry::Item(item));
                }
                if out.is_empty() && filter.is_active() {
                    out.push(ListEntry::Header(t("No tasks match the filter.")));
                }
            }
        } else {
            let is_primary = |todo: &TodoItem| query.matches(todo) == Some(SearchMatch::Primary);

            // 1. Suchergebnisse in aktueller Liste
            let current_list_results: Vec<_> = items.iter().filter(|todo| {
                (include_done || !todo.done)
                    && filter.matches(todo, today)
                    && is_primary(todo)
            }).cloned().collect();

            if !current_list_results.is_empty() {
                out.push(ListEntry::Header(t("Search results in current list")));
                for item in current_list_results.clone() {
                    out.push(ListEntry::Item(item));
                }
            }

            // 2. Suchergebnisse bei allen offenen Todos
            let open_results: Vec<_> = items.iter().filter(|todo| {
                !todo.done && is_primary(todo)
            }).cloned().collect();
            
            let open_results_filtered: Vec<_> = open_results.into_iter().filter(|todo| {
                !current_list_results.iter().any(|c| c.key.line_index == todo.key.line_index && c.key.marker == todo.key.marker)
            }).collect();

            if !open_results_filtered.is_empty() {
                out.push(ListEntry::Header(t("Search results in all open To-dos")));
                for item in open_results_filtered {
                    out.push(ListEntry::Item(item));
                }
            }

            // 3. Sekundäre Treffer: Text nur in Projekt, Ort oder Notiz
            //    (nur offene; abgeschlossene kommen ganz unten)
            let secondary_results: Vec<_> = items.iter().filter(|todo| {
                !todo.done && query.matches(todo) == Some(SearchMatch::Secondary)
            }).cloned().collect();

            if !secondary_results.is_empty() {
                out.push(ListEntry::Header(t("Also found in project, place or note")));
                for item in secondary_results {
                    out.push(ListEntry::Item(item));
                }
            }

            // 4. Abgeschlossene Todos ganz unten: erst Titel-Treffer, dann
            //    Treffer nur in Projekt, Ort oder Notiz
            let in_current = |todo: &TodoItem| current_list_results.iter().any(|c| {
                c.key.line_index == todo.key.line_index && c.key.marker == todo.key.marker
            });
            let mut done_results: Vec<_> = items.iter().filter_map(|todo| {
                if !todo.done || in_current(todo) {
                    return None;
                }
                query.matches(todo).map(|m| (m == SearchMatch::Secondary, todo.clone()))
            }).collect();
            done_results.sort_by_key(|(secondary, _)| *secondary);

            if !done_results.is_empty() {
                out.push(ListEntry::Header(t("Search results in completed To-dos")));
                for (_, item) in done_results {
                    out.push(ListEntry::Item(item));
                }
            }
        }

        let anchors = self
            .list_view
            .borrow()
            .as_ref()
            .map(visible_rows)
            .unwrap_or_default();
        let update = self.apply_entries(out);
        if let ListUpdate::Partial { refocus_y } = update {
            self.keep_rows_in_place(anchors, refocus_y);
        }

        // Auswahl wiederherstellen, ohne ihr hinterherzuscrollen — sonst
        // springt die Sicht z. B. der nach „Erledigt" verschobenen Aufgabe
        // hinterher. Die Scroll-Position bleibt beim Neuaufbau stabil.
        if let Some(key) = selected_key
            && let Some(list_view) = self.list_view.borrow().as_ref()
                && let Some(model) = list_view.model()
                    && let Ok(selection) = model.downcast::<gtk::SingleSelection>() {
                        for i in 0..self.store.n_items() {
                            if let Some(obj) = self.store.item(i)
                                && let Ok(boxed) = obj.downcast::<BoxedAnyObject>() {
                                    let entry = boxed.borrow::<ListEntry>();
                                    if let ListEntry::Item(todo) = &*entry
                                        && todo.key == key {
                                            selection.set_selected(i);
                                            break;
                                        }
                                }
                        }
                    }

        // Beim Teilaustausch übernimmt das `keep_rows_in_place`.
        if update == ListUpdate::Full
            && let Some(pos) = scroll_pos
            && let Some(scrolled) = self.scrolled_window.borrow().as_ref() {
                // Nach dem Komplettaustausch kennt die ListView ihre Höhe
                // zunächst nur geschätzt; ein einzelner Idle-Restore klemmt die
                // Position dann auf einen zu kleinen Wert. Daher über einige
                // Frames erneut anwenden, bis die Zeilen vermessen sind.
                let adj = scrolled.vadjustment();
                let frames = std::cell::Cell::new(0u8);
                scrolled.add_tick_callback(move |_, _| {
                    let max = (adj.upper() - adj.page_size()).max(0.0);
                    adj.set_value(pos.min(max));
                    frames.set(frames.get() + 1);
                    if frames.get() >= 3 {
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                });
            }
    }

    /// Nach dem nächsten Layout, noch vor dem Zeichnen, so scrollen, dass
    /// die oberste noch vorhandene der vorher sichtbaren Zeilen pixelgenau
    /// dort steht, wo sie stand. Die Anpassung klemmt GtkAdjustment selbst:
    /// rutscht unten nichts mehr nach, bewegt sich die Ansicht nach unten.
    ///
    /// Die ListView hält ihre Position sonst über einen eigenen Anker; der
    /// geht verloren, wenn die Zeile verschwindet, aus der heraus geklickt
    /// wurde (der „+“-Knopf im Picker), und die Sicht springt.
    fn keep_rows_in_place(&self, anchors: Vec<(BoxedAnyObject, f32)>, refocus_y: Option<f32>) {
        if anchors.is_empty() {
            return;
        }
        let Some(list_view) = self.list_view.borrow().clone() else {
            return;
        };
        let Some(clock) = list_view.frame_clock() else {
            return;
        };
        let store = self.store.clone();
        let handler: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::new(RefCell::new(None));
        let handler_inner = Rc::clone(&handler);
        let tries = Cell::new(0u8);
        let lv = list_view.clone();
        let id = clock.connect_layout(move |clock| {
            let now = visible_rows(&lv);
            let found = anchors.iter().find_map(|(obj, before)| {
                now.iter().find(|(o, _)| o == obj).map(|(_, after)| after - before)
            });
            let done = match found {
                Some(delta) => {
                    // Was die Adjustment nach dem Klemmen tatsächlich verschoben hat.
                    let mut applied = 0.0;
                    if delta.abs() >= 0.5 && let Some(adj) = lv.vadjustment() {
                        let before = adj.value();
                        adj.set_value(before + f64::from(delta));
                        applied = (adj.value() - before) as f32;
                    }
                    // Fokus der Zeile geben, die nach der Korrektur dort
                    // steht, wo die fokussierte stand (Tastaturbedienung).
                    // Gemessen wird noch im Layout vor der Korrektur.
                    if let Some(y) = refocus_y {
                        focus_row_at(&lv, y + applied);
                    }
                    true
                }
                // Die ListView ist so weit gesprungen, dass keine der
                // Zeilen mehr gebaut ist: erst zurückholen, dann messen.
                None => {
                    let target = anchors.iter().find_map(|(obj, _)| {
                        (0..store.n_items()).find(|&i| {
                            store.item(i).is_some_and(|o| o.as_ptr() == obj.upcast_ref::<glib::Object>().as_ptr())
                        })
                    });
                    tries.set(tries.get() + 1);
                    match target {
                        Some(pos) if tries.get() <= 3 => {
                            lv.scroll_to(pos, gtk::ListScrollFlags::NONE, None);
                            false
                        }
                        _ => true,
                    }
                }
            };
            if done && let Some(id) = handler_inner.borrow_mut().take() {
                clock.disconnect(id);
            }
        });
        *handler.borrow_mut() = Some(id);
    }

    /// Die Liste auf `entries` bringen, ohne sie erst zu leeren.
    ///
    /// Vorher wurde der Store bei jedem Neuaufbau geleert und neu befüllt:
    /// die ListView sprang dabei an den Anfang, baute jede Zeile neu und
    /// wurde dann zurückgescrollt — die Liste blinkte. Jetzt werden nur die
    /// Zeilen eingefügt oder entfernt, die sich geändert haben; alle anderen
    /// behalten Objekt, Zeile und Position.
    ///
    /// `Full`, wenn alles ersetzt wurde, weil sich Zustand geändert hat, den
    /// jede Zeile beim Binden ausliest.
    fn apply_entries(&self, entries: Vec<ListEntry>) -> ListUpdate {
        let context = RowContext {
            highlight: self.recently_updated.borrow().clone(),
            selection_mode: self.selection_mode.get(),
            selected: self.selected_markers.borrow().clone(),
            compact: self.compact.get(),
            myday: self.myday_view(),
            project_colors: {
                let mut pinned: Vec<(String, String)> = self
                    .preferences
                    .borrow()
                    .project_colors
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                pinned.sort();
                pinned
            },
        };
        let previous = self.row_context.replace(Some(context.clone()));
        let full_rebuild = previous.as_ref().is_none_or(|prev| {
            prev.selection_mode != context.selection_mode
                || prev.compact != context.compact
                || prev.myday != context.myday
                || prev.project_colors != context.project_colors
        });

        // Marker, deren Hervorhebung oder Auswahl sich geändert hat: deren
        // Zeilen müssen neu gebunden werden, auch wenn der Eintrag gleich ist.
        let mut dirty: HashSet<String> = HashSet::new();
        if let Some(prev) = previous.as_ref() {
            if prev.highlight != context.highlight {
                dirty.extend(prev.highlight.iter().cloned());
                dirty.extend(context.highlight.iter().cloned());
            }
            dirty.extend(prev.selected.symmetric_difference(&context.selected).cloned());
        }
        let reusable = |entry: &ListEntry| match entry {
            ListEntry::Item(todo) => todo.key.marker.as_ref().is_none_or(|m| !dirty.contains(m)),
            _ => true,
        };

        let old: Vec<BoxedAnyObject> = (0..self.store.n_items())
            .filter_map(|i| self.store.item(i).and_downcast::<BoxedAnyObject>())
            .collect();
        if full_rebuild {
            let objects: Vec<BoxedAnyObject> = entries.into_iter().map(BoxedAnyObject::new).collect();
            self.store.splice(0, old.len() as u32, &objects);
            return ListUpdate::Full;
        }

        let same = |obj: &BoxedAnyObject, entry: &ListEntry| {
            reusable(entry) && *obj.borrow::<ListEntry>() == *entry
        };

        // Längste gemeinsame Teilfolge: alles darin bleibt mit seinem Objekt
        // an Ort und Stelle. Ein einziger splice über den ganzen geänderten
        // Bereich reicht nicht — wandert eine Aufgabe von unten (Picker)
        // nach oben, umfasst er fast die ganze Liste, und die ListView rät
        // dann nur noch, wo sie stand.
        let (n, m) = (old.len(), entries.len());
        let mut lcs = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * (m + 1) + j] = if same(&old[i], &entries[j]) {
                    lcs[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + j + 1])
                };
            }
        }

        // Abschnitte (alte Position, Anzahl entfernt, Bereich neu) sammeln …
        let mut hunks: Vec<(usize, usize, std::ops::Range<usize>)> = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && same(&old[i], &entries[j]) {
                i += 1;
                j += 1;
                continue;
            }
            let (start_i, start_j) = (i, j);
            while (i < n || j < m) && !(i < n && j < m && same(&old[i], &entries[j])) {
                if j >= m || (i < n && lcs[(i + 1) * (m + 1) + j] >= lcs[i * (m + 1) + j + 1]) {
                    i += 1;
                } else {
                    j += 1;
                }
            }
            hunks.push((start_i, i - start_i, start_j..j));
        }

        if hunks.is_empty() {
            return ListUpdate::Unchanged;
        }

        let refocus_y = self.release_list_focus();

        // … und von hinten anwenden, damit die vorderen Positionen stimmen.
        let mut entries: Vec<Option<ListEntry>> = entries.into_iter().map(Some).collect();
        for (pos, removed, range) in hunks.into_iter().rev() {
            let added: Vec<BoxedAnyObject> = range
                .filter_map(|k| entries[k].take())
                .map(BoxedAnyObject::new)
                .collect();
            self.store.splice(pos as u32, removed as u32, &added);
        }
        ListUpdate::Partial { refocus_y }
    }

    /// Liegt der Fokus in der Liste, ihn abnehmen und die y-Position seiner
    /// Zeile liefern. Verschwindet die fokussierte Zeile (der „+“-Knopf im
    /// Picker), gibt GtkListBase den Fokus sonst einer Ersatzzeile und
    /// scrollt zu ihr — bis an den Anfang der Liste.
    fn release_list_focus(&self) -> Option<f32> {
        let window = self.window.upgrade()?;
        let list_view = self.list_view.borrow().clone()?;
        let focus = gtk::prelude::GtkWindowExt::focus(&window)?;
        if !focus.is_ancestor(&list_view) {
            return None;
        }
        let mut row = focus;
        while row.parent().as_ref() != Some(list_view.upcast_ref()) {
            row = row.parent()?;
        }
        let y = row.compute_point(&list_view, &gtk::graphene::Point::new(0.0, 0.0))?.y();
        gtk::prelude::GtkWindowExt::set_focus(&window, None::<&gtk::Widget>);
        Some(y + row.height() as f32 / 2.0)
    }

    fn persist_preferences(&self) {
        let prefs = self.preferences.borrow().clone();
        if let Err(err) = write_preferences(&prefs) {
            eprintln!("{}: {err}", t("Could not save settings: {}"));
        }
    }

    fn save_item(self: &Rc<Self>, updated: &TodoItem) {
        self.submit(data::PendingOp::Update {
            item: updated.clone(),
        });
        self.show_undo_toast(&t("Updated: {}").replace("{}", &updated.title));
    }

    fn open_entry_at(self: &Rc<Self>, position: u32) {
        let Some(obj) = self.store.item(position) else {
            return;
        };
        let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
            return;
        };
        let (item, picker) = {
            let entry = todo_obj.borrow::<ListEntry>();
            match &*entry {
                ListEntry::Item(todo) => (Some(todo.clone()), false),
                ListEntry::PickerItem(todo) => (Some(todo.clone()), true),
                ListEntry::Header(_) => (None, false),
            }
        };

        let Some(todo) = item else {
            return;
        };

        // Im Planungs-Picker öffnet Aktivieren (Enter/Klick) den normalen
        // Bearbeiten-Dialog; in „Mein Tag" übernimmt nur das Plus (bzw. die
        // Leertaste).
        if picker {
            self.show_details_dialog(&todo);
            return;
        }

        // Im Auswahlmodus toggelt ein Klick auf die Zeile die Auswahl
        // statt den Bearbeiten-Dialog zu öffnen.
        if self.selection_mode.get() {
            self.toggle_selection_at(position);
            return;
        }

        self.show_details_dialog(&todo);
    }

    /// Auswahl an einer Listenposition umschalten (Klick auf die Zeile oder
    /// Leertaste im Auswahlmodus) und die Zeile neu binden, damit Checkbox
    /// und Hervorhebung folgen.
    fn toggle_selection_at(self: &Rc<Self>, position: u32) {
        let Some(obj) = self.store.item(position) else {
            return;
        };
        let Ok(todo_obj) = obj.downcast::<BoxedAnyObject>() else {
            return;
        };
        let marker = match &*todo_obj.borrow::<ListEntry>() {
            ListEntry::Item(todo) => todo.key.marker.clone(),
            _ => None,
        };
        let Some(marker) = marker else {
            return;
        };
        let selected = !self.selected_markers.borrow().contains(marker.as_str());
        self.toggle_selection_marker(&marker, selected);
        self.store.splice(position, 1, &[todo_obj]);
    }

    /// Löschen per Entf-Taste: respektiert die „Ohne Rückfrage löschen"-
    /// Einstellung und zeigt sonst denselben Bestätigungsdialog wie der
    /// Bearbeiten-Dialog; danach Undo-Toast.
    fn request_delete(self: &Rc<Self>, todo: &TodoItem) {
        let perform_delete = Rc::new({
            let state = Rc::clone(self);
            let todo = todo.clone();
            move || {
                state.submit(data::PendingOp::Delete {
                    keys: vec![todo.key.clone()],
                });
                state.show_undo_toast(&t("Deleted: {}").replace("{}", &todo.title));
            }
        });

        if self.skip_delete_confirmation() {
            perform_delete();
            return;
        }

        let Some(parent) = self.window.upgrade() else {
            perform_delete();
            return;
        };

        let confirm_dialog = AlertDialog::builder().modal(true).build();
        confirm_dialog.set_message(&t("Delete this entry?"));
        confirm_dialog.set_detail(&t("This cannot be undone."));
        confirm_dialog.set_buttons(&[&t("Delete"), &t("Cancel")]);
        confirm_dialog.set_default_button(1);
        confirm_dialog.set_cancel_button(1);

        let perform_delete_cb = perform_delete.clone();
        confirm_dialog.choose(
            Some(&parent),
            Option::<&gio::Cancellable>::None,
            move |result| {
                if let Ok(0) = result {
                    perform_delete_cb();
                }
            },
        );
    }

    /// Die zuletzt angelegte Aufgabe mit diesem Titel als neue offene
    /// Aufgabe duplizieren (Issue #6): Projekte, Kontexte, Notiz und
    /// Wiederholung bleiben erhalten; Fälligkeit wird wie bei einer
    /// Neuanlage auf heute gesetzt.
    fn duplicate_by_title(self: &Rc<Self>, title: &str) {
        let source = {
            let items = self.cached_items.borrow();
            items
                .iter()
                .filter(|item| item.title == title)
                .max_by_key(|item| item.key.line_index)
                .cloned()
        };
        let Some(source) = source else {
            return;
        };

        let mut copy = source;
        copy.done = false;
        copy.myday = None;
        let today = Local::now().date_naive();
        copy.due = Some(NaiveDateTime::new(today, DEFAULT_DUE_TIME));
        copy.key = data::TodoKey {
            line_index: 0,
            marker: None,
        };

        match data::item_line(&copy) {
            Ok((line, marker)) => {
                self.submit(data::PendingOp::Add {
                    line,
                    marker: marker.clone(),
                });
                self.mark_recently_updated(marker);
                self.show_undo_toast(&t("Duplicated: {}").replace("{}", title));
            }
            Err(err) => self.show_error(&err.to_string()),
        }
    }

    // ----- Mehrfachauswahl (Issue #8) ------------------------------------

    fn set_selection_mode(self: &Rc<Self>, active: bool) {
        if self.selection_mode.get() == active {
            return;
        }
        self.selection_mode.set(active);
        if !active {
            self.selected_markers.borrow_mut().clear();
        }
        if let Some(revealer) = self.selection_bar.borrow().as_ref() {
            revealer.set_reveal_child(active);
        }
        if let Some(toggle) = self.selection_toggle.borrow().as_ref()
            && toggle.is_active() != active {
                toggle.set_active(active);
            }
        self.update_selection_count();
        self.repopulate_store();
    }

    /// Kompaktmodus (Issue #12) umschalten und die sichtbaren Zeilen
    /// aktualisieren; das Fenster bekommt zusätzlich die CSS-Klasse
    /// `compact` für Touch-Anpassungen.
    fn set_compact(self: &Rc<Self>, compact: bool) {
        if self.compact.get() == compact {
            return;
        }
        self.compact.set(compact);
        if let Some(window) = self.window.upgrade() {
            if compact {
                window.add_css_class("compact");
            } else {
                window.remove_css_class("compact");
            }
        }
        self.refresh_row_compact_state();
        // Bereits gebundene Zeilen neu aufbauen: der Modus kann sich ändern,
        // bevor die ersten Zeilen gebunden wurden (Start bei schmalem Fenster).
        self.repopulate_store();
    }

    /// Sichtbarkeiten der Zeilen-Buttons an den Kompaktmodus anpassen.
    /// Nötig, weil die Zeilen beim Umschalten bereits gebunden sind.
    fn refresh_row_compact_state(&self) {
        let Some(list_view) = self.list_view.borrow().as_ref().cloned() else {
            return;
        };
        let compact = self.compact.get();
        let selection_mode = self.selection_mode.get();
        let children = list_view.observe_children();
        for i in 0..children.n_items() {
            let Some(child) = children.item(i) else {
                continue;
            };
            let Ok(list_item) = child.downcast::<gtk::ListItem>() else {
                continue;
            };
            for button_key in [
                "todo-myday-btn",
                "todo-today-btn",
                "todo-button",
                "todo-weekend-btn",
                "todo-sometimes-btn",
            ] {
                if let Some(btn_ref_ptr) = unsafe {
                    list_item.data::<glib::WeakRef<gtk::Button>>(button_key)
                }
                    && let Some(btn) = unsafe { btn_ref_ptr.as_ref() }.upgrade() {
                        btn.set_visible(!selection_mode && !compact);
                    }
            }
            if let Some(box_ref_ptr) = unsafe {
                list_item.data::<glib::WeakRef<gtk::Box>>("todo-actions")
            }
                && let Some(actions) = unsafe { box_ref_ptr.as_ref() }.upgrade() {
                    actions.set_visible(!selection_mode && !compact);
                }
            if let Some(menu_ref_ptr) = unsafe {
                list_item.data::<glib::WeakRef<gtk::MenuButton>>("todo-menu-btn")
            }
                && let Some(menu_widget) = unsafe { menu_ref_ptr.as_ref() }.upgrade() {
                    menu_widget.set_visible(!selection_mode && compact);
                    if compact {
                        menu_widget.add_css_class("compact-touch");
                    } else {
                        menu_widget.remove_css_class("compact-touch");
                    }
                }
            if let Some(check_ref_ptr) = unsafe {
                list_item.data::<glib::WeakRef<gtk::CheckButton>>("todo-check")
            }
                && let Some(check_widget) = unsafe { check_ref_ptr.as_ref() }.upgrade() {
                    if compact {
                        check_widget.add_css_class("compact-touch");
                    } else {
                        check_widget.remove_css_class("compact-touch");
                    }
                }
        }
    }

    fn toggle_selection_marker(self: &Rc<Self>, marker: &str, selected: bool) {
        {
            let mut set = self.selected_markers.borrow_mut();
            if selected {
                set.insert(marker.to_string());
            } else {
                set.remove(marker);
            }
        }
        self.update_selection_count();
    }

    fn update_selection_count(&self) {
        if let Some(label) = self.selection_count_label.borrow().as_ref() {
            let count = self.selected_markers.borrow().len();
            label.set_text(&t("{} selected").replace("{}", &count.to_string()));
        }
    }

    /// Auswahl-Marker auf TodoKeys der aktuell geladenen Einträge abbilden.
    fn selected_items(&self) -> Vec<TodoItem> {
        let set = self.selected_markers.borrow();
        self.cached_items
            .borrow()
            .iter()
            .filter(|item| {
                item.key
                    .marker
                    .as_deref()
                    .map(|m| set.contains(m))
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    fn selected_keys(&self) -> Vec<data::TodoKey> {
        self.selected_items().into_iter().map(|item| item.key).collect()
    }

    /// Gemeinsamer Abschluss aller Massenaktionen: Modus verlassen,
    /// Änderung einreihen, Undo-Toast mit Anzahl zeigen.
    fn submit_bulk_action(self: &Rc<Self>, op: data::PendingOp, count: usize, message: &str) {
        self.set_selection_mode(false);
        self.submit(op);
        self.show_undo_toast(&message.replace("{}", &count.to_string()));
    }

    fn bulk_complete(self: &Rc<Self>, done: bool) {
        let keys = self.selected_keys();
        if keys.is_empty() {
            return;
        }
        let message = if done {
            t("{} items completed")
        } else {
            t("{} items reopened")
        };
        let count = keys.len();
        self.submit_bulk_action(data::PendingOp::SetDone { keys, done }, count, &message);
    }

    fn bulk_set_due(self: &Rc<Self>, target: data::DueTarget) {
        let items = self.selected_items();
        if items.is_empty() {
            return;
        }
        // "Morgen"/"Nächstes Wochenende" springt beim zweiten Druck eine Stufe
        // weiter — aber nur, wenn *alle* ausgewählten Einträge schon auf der
        // ersten Stufe stehen, damit die Gruppe auf einem Datum landet.
        let dues: Vec<Option<NaiveDateTime>> = items.iter().map(|item| item.due).collect();
        let target = data::resolve_target_batch(target, &dues);
        let count = items.len();
        let keys = items.into_iter().map(|item| item.key).collect();
        self.submit_bulk_action(
            data::PendingOp::SetDue { keys, target },
            count,
            &t("Due date set for {} items"),
        );
    }

    fn bulk_delete(self: &Rc<Self>) {
        let keys = self.selected_keys();
        if keys.is_empty() {
            return;
        }

        let perform_delete = Rc::new({
            let state = Rc::clone(self);
            move || {
                state.submit_bulk_action(
                    data::PendingOp::Delete { keys: keys.clone() },
                    keys.len(),
                    &t("{} items deleted"),
                );
            }
        });

        if self.skip_delete_confirmation() {
            perform_delete();
            return;
        }

        let Some(parent) = self.window.upgrade() else {
            perform_delete();
            return;
        };

        let count = self.selected_markers.borrow().len();
        let confirm_dialog = AlertDialog::builder().modal(true).build();
        confirm_dialog.set_message(
            &t("Delete {} items?").replace("{}", &count.to_string()),
        );
        confirm_dialog.set_detail(&t("This cannot be undone."));
        confirm_dialog.set_buttons(&[&t("Delete"), &t("Cancel")]);
        confirm_dialog.set_default_button(1);
        confirm_dialog.set_cancel_button(1);

        let perform_delete_cb = perform_delete.clone();
        confirm_dialog.choose(
            Some(&parent),
            Option::<&gio::Cancellable>::None,
            move |result| {
                if let Ok(0) = result {
                    perform_delete_cb();
                }
            },
        );
    }

    fn bulk_assign(self: &Rc<Self>) {
        let keys = self.selected_keys();
        if keys.is_empty() {
            return;
        }
        let Some(parent) = self.window.upgrade() else {
            self.show_error(&t("No window available"));
            return;
        };

        let dialog = adw::Window::builder()
            .title(t("Assign project/context"))
            .transient_for(&parent)
            .modal(true)
            .default_width(380)
            .build();
        dialog.set_destroy_with_parent(true);

        let key_controller = gtk::EventControllerKey::new();
        let dialog_for_esc = dialog.clone();
        key_controller.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gdk::Key::Escape {
                dialog_for_esc.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.add_controller(key_controller);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(20);
        content.set_margin_end(20);

        let (known_projects, known_contexts) = self.collect_existing_tags();

        let (project_entry, project_input_box) =
            create_suggestion_entry("", &known_projects, "+");
        let project_row = gtk::Box::new(gtk::Orientation::Vertical, 4);
        project_row.append(&gtk::Label::builder().label(t("Project (+)")).xalign(0.0).build());
        project_row.append(&project_input_box);
        content.append(&project_row);

        let (context_entry, context_input_box) =
            create_suggestion_entry("", &known_contexts, "@");
        let context_row = gtk::Box::new(gtk::Orientation::Vertical, 4);
        context_row.append(&gtk::Label::builder().label(t("Location (@)")).xalign(0.0).build());
        context_row.append(&context_input_box);
        content.append(&context_row);

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let cancel_btn = gtk::Button::with_label(&t("Cancel"));
        let assign_btn = gtk::Button::with_label(&t("Assign"));
        assign_btn.add_css_class("suggested-action");
        buttons.append(&cancel_btn);
        buttons.append(&assign_btn);
        content.append(&buttons);
        dialog.set_content(Some(&content));
        dialog.set_default_widget(Some(&assign_btn));

        let dialog_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| {
            dialog_cancel.close();
        });

        let state = Rc::clone(self);
        let dialog_assign = dialog.clone();
        assign_btn.connect_clicked(move |_| {
            let projects = data::split_tag_input(&project_entry.text(), '+');
            let contexts = data::split_tag_input(&context_entry.text(), '@');
            if projects.is_empty() && contexts.is_empty() {
                dialog_assign.close();
                return;
            }
            dialog_assign.close();
            state.submit_bulk_action(
                data::PendingOp::Assign {
                    keys: keys.clone(),
                    projects,
                    contexts,
                },
                keys.len(),
                &t("{} items updated"),
            );
        });

        dialog.present();
    }

    fn show_details_dialog(self: &Rc<Self>, todo: &TodoItem) {
        let Some(parent) = self.window.upgrade() else {
            self.show_error(&t("No window available"));
            return;
        };

        // AdwDialog: floating on the desktop, a full-width sheet on phones.
        // Cancel/Save sit in the header bar so they are always reachable;
        // the content scrolls.
        let dialog = adw::Dialog::builder()
            .title(t("Edit task"))
            .content_width(480)
            .content_height(680)
            .build();

        let cancel_btn = gtk::Button::with_label(&t("Cancel"));
        let save_btn = gtk::Button::with_label(&t("Save"));
        save_btn.add_css_class("suggested-action");
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header.pack_start(&cancel_btn);
        header.pack_end(&save_btn);
        dialog.set_default_widget(Some(&save_btn));

        let page = adw::PreferencesPage::new();

        // --- Title, project, place ---
        let main_group = adw::PreferencesGroup::new();
        let title_row = adw::EntryRow::builder()
            .title(t("Title"))
            .text(&todo.title)
            .activates_default(true)
            .build();
        main_group.add(&title_row);

        let (known_projects, known_contexts) = self.collect_existing_tags();
        let project_row = adw::EntryRow::builder()
            .title(t("Project (+)"))
            .text(todo.projects.iter().map(|p| format!("+{}", p)).collect::<Vec<_>>().join(" "))
            .activates_default(true)
            .build();
        add_tag_suggestions(&project_row, &known_projects, '+');
        main_group.add(&project_row);

        let context_row = adw::EntryRow::builder()
            .title(t("Location (@)"))
            .text(todo.contexts.iter().map(|c| format!("@{}", c)).collect::<Vec<_>>().join(" "))
            .activates_default(true)
            .build();
        add_tag_suggestions(&context_row, &known_contexts, '@');
        main_group.add(&context_row);
        page.add(&main_group);

        // --- Due date, repeat, done ---
        let plan_group = adw::PreferencesGroup::new();
        let due = Rc::new(Cell::new(todo.due));
        let due_row = adw::ActionRow::builder().title(t("Due date")).build();
        let clear_due_btn = gtk::Button::builder()
            .icon_name("edit-clear-symbolic")
            .tooltip_text(t("Remove due date"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        set_a11y_label(&clear_due_btn, &t("Remove due date"));
        let due_menu = gtk::MenuButton::builder()
            .icon_name("x-office-calendar-symbolic")
            .tooltip_text(t("Choose date"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        set_a11y_label(&due_menu, &t("Choose date"));
        due_row.add_suffix(&clear_due_btn);
        due_row.add_suffix(&due_menu);
        due_row.set_activatable_widget(Some(&due_menu));

        let refresh_due: Rc<dyn Fn()> = Rc::new(clone!(
            #[weak] due_row,
            #[weak] clear_due_btn,
            #[strong] due,
            move || {
                match due.get() {
                    Some(value) => {
                        let today = Local::now().date_naive();
                        due_row.set_subtitle(&glib::markup_escape_text(&friendly_due(value, today)));
                        clear_due_btn.set_visible(true);
                    }
                    None => {
                        due_row.set_subtitle(&t("None"));
                        clear_due_btn.set_visible(false);
                    }
                }
            }
        ));
        refresh_due();

        // Date popover: quick choices, a calendar and an optional time.
        let due_popover = gtk::Popover::new();
        let due_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .build();
        let quick_box = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(3)
            .min_children_per_line(2)
            .row_spacing(4)
            .column_spacing(4)
            .homogeneous(true)
            .build();
        let calendar = gtk::Calendar::new();
        let time_entry = gtk::Entry::builder()
            .placeholder_text("HH:MM")
            .max_width_chars(6)
            .width_chars(6)
            .input_purpose(gtk::InputPurpose::Digits)
            .build();
        let syncing = Rc::new(Cell::new(false));
        let sync_picker: Rc<dyn Fn()> = Rc::new(clone!(
            #[weak] calendar,
            #[weak] time_entry,
            #[strong] due,
            #[strong] syncing,
            move || {
                syncing.set(true);
                if let Some(value) = due.get() {
                    if value.date().year() != 9999
                        && let Ok(dt) = glib::DateTime::from_local(
                            value.date().year(),
                            value.date().month() as i32,
                            value.date().day() as i32,
                            12, 0, 0.0,
                        )
                    {
                        calendar.select_day(&dt);
                    }
                    if value.time() == DEFAULT_DUE_TIME {
                        time_entry.set_text("");
                    } else {
                        time_entry.set_text(&value.format("%H:%M").to_string());
                    }
                }
                syncing.set(false);
            }
        ));
        sync_picker();

        for (target, label) in [
            (data::DueTarget::Today, t("Today")),
            (data::DueTarget::Tomorrow, t("Tomorrow")),
            (data::DueTarget::Weekend, t("Next weekend")),
            (data::DueTarget::InAWeek, t("In a week")),
            (data::DueTarget::Sometime, t("Sometimes")),
        ] {
            let btn = gtk::Button::with_label(&label);
            btn.connect_clicked(clone!(
                #[strong] due,
                #[strong] refresh_due,
                #[strong] sync_picker,
                #[weak] due_popover,
                move |_| {
                    let current = due.get();
                    due.set(Some(data::due_for_target(data::resolve_target(target, current), current)));
                    refresh_due();
                    sync_picker();
                    due_popover.popdown();
                }
            ));
            quick_box.append(&btn);
        }
        due_box.append(&quick_box);
        due_box.append(&calendar);

        calendar.connect_day_selected(clone!(
            #[strong] due,
            #[strong] refresh_due,
            #[strong] syncing,
            move |calendar| {
                if syncing.get() {
                    return;
                }
                let picked = calendar.date();
                let Some(date) = NaiveDate::from_ymd_opt(
                    picked.year(),
                    picked.month() as u32,
                    picked.day_of_month() as u32,
                ) else {
                    return;
                };
                let time = due
                    .get()
                    .filter(|d| d.date().year() != 9999)
                    .map(|d| d.time())
                    .unwrap_or(DEFAULT_DUE_TIME);
                due.set(Some(NaiveDateTime::new(date, time)));
                refresh_due();
            }
        ));

        let time_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let time_label = gtk::Label::builder().label(t("Time")).xalign(0.0).hexpand(true).build();
        time_row.append(&time_label);
        time_row.append(&time_entry);
        due_box.append(&time_row);
        time_entry.connect_changed(clone!(
            #[strong] due,
            #[strong] refresh_due,
            #[strong] syncing,
            move |entry| {
                if syncing.get() {
                    return;
                }
                let text = entry.text();
                let text = text.trim();
                let time = if text.is_empty() {
                    Some(DEFAULT_DUE_TIME)
                } else {
                    NaiveTime::parse_from_str(text, "%H:%M").ok()
                };
                let Some(time) = time else {
                    entry.add_css_class("error");
                    return;
                };
                entry.remove_css_class("error");
                let date = due
                    .get()
                    .filter(|d| d.date().year() != 9999)
                    .map(|d| d.date())
                    .unwrap_or_else(|| Local::now().date_naive());
                due.set(Some(NaiveDateTime::new(date, time)));
                refresh_due();
            }
        ));
        due_popover.set_child(Some(&due_box));
        due_menu.set_popover(Some(&due_popover));

        clear_due_btn.connect_clicked(clone!(
            #[strong] due,
            #[strong] refresh_due,
            move |_| {
                due.set(None);
                refresh_due();
            }
        ));
        plan_group.add(&due_row);

        let recurrence_values = ["", "daily", "weekly", "monthly"];
        let recurrence_list = gtk::StringList::new(&[&t("None"), &t("Daily"), &t("Weekly"), &t("Monthly")]);
        let recurrence_row = adw::ComboRow::builder()
            .title(t("Recurrence"))
            .model(&recurrence_list)
            .selected(
                todo.recurrence
                    .as_deref()
                    .and_then(|r| recurrence_values.iter().position(|v| v == &r))
                    .unwrap_or(0) as u32,
            )
            .build();
        plan_group.add(&recurrence_row);

        let done_row = adw::SwitchRow::builder().title(t("Done")).active(todo.done).build();
        plan_group.add(&done_row);

        // Completing an open task can carry a short comment, appended to the
        // title as "(comment)".
        let comment_row = adw::EntryRow::builder()
            .title(t("Comment"))
            .activates_default(true)
            .visible(false)
            .build();
        if !todo.done {
            done_row.connect_active_notify(clone!(
                #[weak] comment_row,
                move |row| comment_row.set_visible(row.is_active())
            ));
        }
        plan_group.add(&comment_row);
        page.add(&plan_group);

        // --- Note ---
        let note_group = adw::PreferencesGroup::builder().title(t("Note")).build();
        let note_buffer = gtk::TextBuffer::builder()
            .text(todo.note.as_deref().unwrap_or(""))
            .build();
        let note_view = gtk::TextView::builder()
            .buffer(&note_buffer)
            .wrap_mode(gtk::WrapMode::WordChar)
            .accepts_tab(false)
            .top_margin(12)
            .bottom_margin(12)
            .left_margin(12)
            .right_margin(12)
            .build();
        note_view.add_css_class("note-view");
        let note_scrolled = gtk::ScrolledWindow::builder()
            .child(&note_view)
            .min_content_height(120)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        note_scrolled.add_css_class("card");
        note_scrolled.set_overflow(gtk::Overflow::Hidden);
        note_group.add(&note_scrolled);
        page.add(&note_group);

        // --- Delete ---
        let delete_group = adw::PreferencesGroup::new();
        let delete_btn = gtk::Button::builder()
            .label(t("Delete task"))
            .halign(gtk::Align::Center)
            .css_classes(["destructive-action", "pill"])
            .build();
        delete_group.add(&delete_btn);
        page.add(&delete_group);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&page));
        dialog.set_child(Some(&toolbar));

        // Ctrl+Enter in the note saves.
        let note_key = gtk::EventControllerKey::new();
        note_key.connect_key_pressed(clone!(
            #[weak] save_btn,
            #[upgrade_or] glib::Propagation::Proceed,
            move |_, key, _, state| {
                let is_enter = key == gdk::Key::Return || key == gdk::Key::KP_Enter;
                if is_enter && state.contains(gdk::ModifierType::CONTROL_MASK) {
                    save_btn.emit_clicked();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        ));
        note_view.add_controller(note_key);

        cancel_btn.connect_clicked(clone!(#[weak] dialog, move |_| {
            dialog.close();
        }));

        let state_delete = self.clone();
        let todo_delete = todo.clone();
        delete_btn.connect_clicked(clone!(#[weak] dialog, move |_| {
            let perform_delete = Rc::new({
                let state_delete = state_delete.clone();
                let todo_delete = todo_delete.clone();
                move || {
                    state_delete.submit(data::PendingOp::Delete {
                        keys: vec![todo_delete.key.clone()],
                    });
                    dialog.close();
                }
            });

            if state_delete.skip_delete_confirmation() {
                perform_delete();
                return;
            }

            if let Some(parent) = state_delete.window.upgrade() {
                let confirm_dialog = AlertDialog::builder().modal(true).build();
                confirm_dialog.set_message(&t("Delete this entry?"));
                confirm_dialog.set_detail(&t("This cannot be undone."));
                confirm_dialog.set_buttons(&[&t("Delete"), &t("Cancel")]);
                confirm_dialog.set_default_button(1);
                confirm_dialog.set_cancel_button(1);
                let perform_delete_cb = perform_delete.clone();
                confirm_dialog.choose(
                    Some(&parent),
                    Option::<&gio::Cancellable>::None,
                    move |result| {
                        if let Ok(0) = result {
                            perform_delete_cb();
                        }
                    },
                );
            } else {
                perform_delete();
            }
        }));

        let state_for_save = Rc::clone(self);
        let base_item = todo.clone();
        save_btn.connect_clicked(clone!(
            #[weak] dialog,
            #[weak] title_row,
            #[weak] project_row,
            #[weak] context_row,
            #[weak] note_buffer,
            #[weak] done_row,
            #[weak] comment_row,
            #[weak] recurrence_row,
            #[strong] due,
            move |_| {
                let mut title_text = title_row.text().trim().to_string();
                if title_text.is_empty() {
                    title_row.add_css_class("error");
                    title_row.grab_focus();
                    return;
                }

                if comment_row.is_visible() {
                    let comment = comment_row.text().trim().to_string();
                    if !comment.is_empty() {
                        title_text = format!("{} ({})", title_text, comment);
                    }
                }

                let rec_values = ["", "daily", "weekly", "monthly"];
                let recurrence_value = rec_values
                    .get(recurrence_row.selected() as usize)
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty());

                let (note_start, note_end) = note_buffer.bounds();
                let note_text = note_buffer.text(&note_start, &note_end, false).to_string();
                let note_value = Some(note_text.trim().to_string()).filter(|n| !n.is_empty());

                let mut updated = base_item.clone();
                updated.title = title_text;
                // `+`/`@` delimit the names here, so multi-word tags survive editing.
                updated.projects = data::split_tag_input(&project_row.text(), '+');
                updated.contexts = data::split_tag_input(&context_row.text(), '@');
                updated.reference = base_item.reference.clone();
                updated.due = due.get();
                updated.recurrence = recurrence_value;
                updated.note = note_value;
                updated.done = done_row.is_active();

                state_for_save.save_item(&updated);
                dialog.close();
            }
        ));
        title_row.connect_changed(|row| row.remove_css_class("error"));

        dialog.present(Some(&parent));
        title_row.grab_focus();
    }

    fn sort_items(&self, items: &mut [TodoItem]) {
        sort_items(items, *self.sort_mode.borrow());
    }

    /// Kanonische Schreibweise je Projekt/Ort (kleingeschriebener Schlüssel →
    /// meistgenutzte Variante), damit Groß-/Kleinschreibungs-Varianten in einer
    /// Gruppe landen.
    fn canonical_tag_maps(&self) -> (HashMap<String, String>, HashMap<String, String>) {
        let items = self.cached_items.borrow();
        let projects = canonical_casing_map(
            items
                .iter()
                .flat_map(|item| item.projects.iter().map(|s| s.as_str())),
        );
        let contexts = canonical_casing_map(
            items
                .iter()
                .flat_map(|item| item.contexts.iter().map(|s| s.as_str())),
        );
        (projects, contexts)
    }

    fn group_label(
        &self,
        mode: SortMode,
        item: &TodoItem,
        canon_projects: &HashMap<String, String>,
        canon_contexts: &HashMap<String, String>,
    ) -> Option<String> {
        match mode {
            SortMode::Topic => Some(t("Topic: {}").replace(
                "{}",
                &item
                    .projects
                    .first()
                    .filter(|s| !s.is_empty())
                    .map(|s| canonicalize_token(canon_projects, s))
                    .unwrap_or_else(|| t("No project")),
            )),
            SortMode::Location => Some(t("Location: {}").replace(
                "{}",
                &item
                    .contexts
                    .first()
                    .filter(|s| !s.is_empty())
                    .map(|s| canonicalize_token(canon_contexts, s))
                    .unwrap_or_else(|| t("No location")),
            )),
            SortMode::Date => None,
        }
    }

    fn show_info(&self, message: &str) {
        let toast = adw::Toast::builder().title(message).build();
        self.overlay.add_toast(toast);
    }

    fn show_error(&self, message: &str) {
        let display_msg = if message.chars().count() > 120 {
            let truncated: String = message.chars().take(120).collect();
            format!("{}…", truncated)
        } else {
            message.to_string()
        };
        let toast = adw::Toast::builder()
            .title(&display_msg)
            .priority(adw::ToastPriority::High)
            .timeout(10)
            .build();
        self.overlay.add_toast(toast);
    }

    /// Handle a ConflictError by showing an alert dialog.
    /// Returns true if the user chose "Overwrite", false otherwise.
    fn handle_conflict(self: &Rc<Self>, err: &anyhow::Error) -> bool {
        if err.downcast_ref::<data::ConflictError>().is_none() {
            return false;
        }
        let Some(parent) = self.window.upgrade() else {
            return false;
        };
        let dialog = AlertDialog::builder().modal(true).build();
        dialog.set_message(&t("File was changed externally"));
        dialog.set_buttons(&[&tc("conflict dialog button", "Reload"), &t("Overwrite"), &t("Cancel")]);
        dialog.set_default_button(0);
        dialog.set_cancel_button(2);

        // The rejected write travels with the error, so "Overwrite" can push
        // exactly the change the user just made.
        let pending = err
            .downcast_ref::<data::ConflictError>()
            .and_then(|c| c.pending_content.clone());

        let state = Rc::clone(self);
        dialog.choose(
            Some(&parent),
            Option::<&gio::Cancellable>::None,
            move |result| {
                match result {
                    Ok(0) => {
                        // Reload — drop our change and take the remote state.
                        state.refresh_in_background();
                    }
                    Ok(1) => {
                        // Overwrite — force our own change through. Restoring
                        // the pre-mutation snapshot here (what this used to do)
                        // uploaded the *old* file and undid everything the
                        // other writer had stored in the meantime.
                        match pending.clone() {
                            Some(content) => state.enqueue(WriteJob::Overwrite(content)),
                            None => {
                                state.show_error(&t("The change could not be applied. Please try again after reloading."));
                                state.refresh_in_background();
                            }
                        }
                    }
                    _ => {}
                }
            },
        );
        true
    }

    /// Show a toast with an "Undo" button after a destructive action.
    fn show_undo_toast(self: &Rc<Self>, message: &str) {
        let toast = adw::Toast::builder()
            .title(message)
            .button_label(t("Undo"))
            .timeout(8)
            .build();
        let state = Rc::clone(self);
        toast.connect_button_clicked(move |_| {
            // Hinter den noch offenen Schreibaufträgen einreihen: rückgängig
            // gemacht wird erst, was auch gespeichert wurde.
            state.enqueue(WriteJob::Undo);
        });
        self.overlay.add_toast(toast);
    }

    /// Schedule periodic reminder checks (every 5 minutes).
    fn schedule_reminder_check(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(300, move || {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            state.check_reminders();
            glib::ControlFlow::Continue
        });
    }

    fn check_reminders(&self) {
        let prefs = self.preferences.borrow();
        if !prefs.enable_reminders {
            return;
        }
        let remind_minutes = prefs.remind_before_minutes;
        drop(prefs);

        let items = self.cached_items.borrow();
        let due_items = data::get_due_reminders(&items, remind_minutes);

        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(app) = window.application() else {
            return;
        };

        let mut notified = self.notified_items.borrow_mut();
        for item in due_items {
            let key = item.key.marker.clone().unwrap_or_else(|| format!("line:{}", item.key.line_index));
            if notified.contains(&key) {
                continue;
            }
            notified.insert(key.clone());

            let notification = gio::Notification::new(&t("Task due"));
            notification.set_body(Some(&item.title));
            app.send_notification(Some(&key), &notification);
        }
    }

    fn install_monitor(self: &Rc<Self>) -> Result<()> {
        let file = gio::File::for_path(data::todo_path());
        let monitor = file.monitor_file(gio::FileMonitorFlags::NONE, Option::<&gio::Cancellable>::None)?;
        monitor.connect_changed(clone!(#[weak(rename_to = state)] self, move |_, _, _, event| {
            use gio::FileMonitorEvent as Event;
            let should_reload = matches!(
                event,
                Event::Changed
                    | Event::ChangesDoneHint
                    | Event::Created
                    | Event::Deleted
                    | Event::Moved
                    | Event::Renamed
                    | Event::AttributeChanged
            );

            if !should_reload {
                return;
            }

            // Über den Fingerprint gehen: so lösen die eigenen Schreibvorgänge
            // weder einen weiteren Reload noch den Hinweis unten aus.
            glib::spawn_future_local(clone!(#[weak] state, async move {
                match state.check_for_updates().await {
                    Ok(true) => {
                        if matches!(event, Event::ChangesDoneHint | Event::Changed | Event::Created) {
                            state.show_info(&t("Changes from file applied"));
                        }
                    }
                    Ok(false) => {}
                    Err(err) => {
                        state.show_error(&t("Update failed: {}").replace("{}", &err.to_string()));
                    }
                }
            }));
        }));
        *self.monitor.borrow_mut() = Some(monitor);
        Ok(())
    }
}

/// Ist die Aufgabe am Stichtag fällig? Fällig wird kalendertagweise
/// beurteilt, nicht nach Uhrzeit: was heute später fällig ist, zählt bereits
/// als fällig. Das "Irgendwann"-Sentinel-Jahr 9999 zählt nie als fällig.
fn due_range_label(range: DueRange) -> String {
    match range {
        DueRange::Any => t("Any time"),
        DueRange::Overdue => t("Overdue"),
        DueRange::Today => t("Due by today"),
        DueRange::Tomorrow => t("Due by tomorrow"),
        DueRange::Week => t("Due within 7 days"),
        DueRange::Month => t("Due within 30 days"),
        DueRange::Undated => t("No date"),
    }
}

/// Inhalt des Filter-Popovers: Fälligkeitszeitraum, Projekte, Orte (als
/// Häkchenlisten, mehrere wählbar). Jede
/// Änderung wirkt sofort auf die Liste und wird in den Einstellungen gemerkt.
/// "Sort by" radio choices at the top of the sort-and-filter popover.
fn build_sort_section(state: &Rc<AppState>) -> gtk::Widget {
    let section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .margin_top(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    let heading = gtk::Label::builder().label(t("Sort by")).xalign(0.0).build();
    heading.add_css_class("heading");
    heading.set_margin_bottom(4);
    section.append(&heading);

    let current = state.sort_mode().to_index();
    let mut first: Option<gtk::CheckButton> = None;
    for (index, label) in [t("+ Topics"), t("@ Locations"), t("Date")].into_iter().enumerate() {
        let radio = gtk::CheckButton::with_label(&label);
        if let Some(first) = &first {
            radio.set_group(Some(first));
        } else {
            first = Some(radio.clone());
        }
        radio.set_active(index as u32 == current);
        radio.connect_toggled(clone!(#[weak] state, move |radio| {
            if radio.is_active() {
                state.set_sort_mode(SortMode::from_index(index as u32));
            }
        }));
        section.append(&radio);
    }
    section.upcast()
}

fn build_filter_panel(state: &Rc<AppState>) -> gtk::Widget {
    let filter = state.filter();
    let panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .width_request(300)
        .build();

    let heading = |text: String| {
        let label = gtk::Label::builder().label(text).xalign(0.0).build();
        label.add_css_class("heading");
        label
    };

    // Früh angelegt, damit jede Änderung ihn (de)aktivieren kann.
    let reset = gtk::Button::with_label(&t("Reset filters"));
    reset.set_sensitive(filter.is_active());

    // Fälligkeit
    let due_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    due_box.append(&heading(t("Due date")));
    // Zeitraum als Untermenü im selben Popover (wie die Untermenüs von
    // GtkPopoverMenu) statt als DropDown: dessen verschachteltes Popup nimmt
    // dem Filter-Popover beim Schließen den Grab, danach schließt es sich bei
    // Klicks daneben nicht mehr.
    let undated = gtk::CheckButton::with_label(&t("Also tasks without a date"));
    undated.set_active(filter.include_undated);
    undated.set_sensitive(filter.due.is_bounded());

    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::SlideLeftRight)
        .vhomogeneous(false)
        .interpolate_size(true)
        .build();

    let range_label = gtk::Label::builder()
        .label(due_range_label(filter.due))
        .xalign(0.0)
        .hexpand(true)
        .build();
    let range_row_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    range_row_content.append(&range_label);
    range_row_content.append(&gtk::Image::from_icon_name("go-next-symbolic"));
    let range_row = gtk::Button::builder().child(&range_row_content).build();
    set_a11y_label(&range_row, &t("Due date"));
    range_row.connect_clicked(clone!(#[weak] stack, move |_| {
        stack.set_visible_child_name("due");
    }));
    due_box.append(&range_row);
    due_box.append(&undated);

    // Unterseite: Zurück-Zeile und die Zeiträume, der gewählte mit Haken.
    let due_page = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    let back_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    back_content.append(&gtk::Image::from_icon_name("go-previous-symbolic"));
    back_content.append(&heading(t("Due date")));
    let back = gtk::Button::builder().child(&back_content).build();
    back.add_css_class("flat");
    back.connect_clicked(clone!(#[weak] stack, move |_| {
        stack.set_visible_child_name("main");
    }));
    due_page.append(&back);
    due_page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let options = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let mut buttons = Vec::new();
    let mut checks = Vec::new();
    for range in DueRange::ALL.iter().copied() {
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.set_opacity(if range == filter.due { 1.0 } else { 0.0 });
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.append(&gtk::Label::builder()
            .label(due_range_label(range))
            .xalign(0.0)
            .hexpand(true)
            .build());
        content.append(&check);
        let option = gtk::Button::builder().child(&content).build();
        option.add_css_class("flat");
        options.append(&option);
        buttons.push((range, option));
        checks.push((range, check));
    }
    let checks = Rc::new(checks);
    for (range, option) in buttons {
        option.connect_clicked(clone!(#[weak] state, #[weak] stack, #[weak] undated, #[weak] reset,
            #[weak] range_label, #[strong] checks, move |_| {
            for (r, check) in checks.iter() {
                check.set_opacity(if *r == range { 1.0 } else { 0.0 });
            }
            range_label.set_label(&due_range_label(range));
            undated.set_sensitive(range.is_bounded());
            state.update_filter(|f| f.due = range);
            reset.set_sensitive(state.filter().is_active());
            stack.set_visible_child_name("main");
        }));
    }
    due_page.append(&options);
    undated.connect_toggled(clone!(#[weak] state, move |check| {
        let on = check.is_active();
        state.update_filter(|f| f.include_undated = on);
    }));
    panel.append(&due_box);

    // Projekte und Orte
    let (projects, contexts) = state.filter_tag_choices();
    let tag_section = |title: String, sigil: &str, none_label: String, names: Vec<String>,
                       selected: &[String], is_project: bool| {
        let section = gtk::Box::new(gtk::Orientation::Vertical, 6);
        section.append(&heading(title));
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let is_selected = |name: &str| {
            let lower = name.to_lowercase();
            selected.iter().any(|s| s.to_lowercase() == lower)
        };
        let entries = names
            .into_iter()
            .map(|name| (format!("{sigil}{name}"), name))
            .chain(std::iter::once((none_label, NO_TAG.to_string())));
        for (label, name) in entries {
            let toggle = gtk::CheckButton::with_label(&label);
            toggle.set_active(is_selected(&name));
            toggle.connect_toggled(clone!(#[weak] state, #[weak] reset, move |_| {
                state.update_filter(|f| {
                    if is_project {
                        f.toggle_project(&name);
                    } else {
                        f.toggle_context(&name);
                    }
                });
                reset.set_sensitive(state.filter().is_active());
            }));
            list.append(&toggle);
        }
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(200)
            .propagate_natural_height(true)
            .child(&list)
            .build();
        section.append(&scroller);
        section
    };
    panel.append(&tag_section(t("Projects"), "+", t("No project"), projects, &filter.projects, true));
    panel.append(&tag_section(t("Places"), "@", t("No location"), contexts, &filter.contexts, false));

    reset.connect_clicked(clone!(#[weak] state, move |button| {
        state.set_filter(TodoFilter::default());
        // Panel neu aufbauen, damit alle Schalter den leeren Filter zeigen.
        if let Some(popover) = button.ancestor(gtk::Popover::static_type())
            .and_then(|w| w.downcast::<gtk::Popover>().ok())
        {
            popover.set_child(Some(&build_filter_panel(&state)));
        }
    }));
    panel.append(&reset);

    stack.add_named(&panel, Some("main"));
    stack.add_named(&due_page, Some("due"));
    stack.upcast()
}

fn is_due_by(todo: &TodoItem, today: NaiveDate) -> bool {
    todo.due
        .map(|d| d.date() <= today && d.date().year() != 9999)
        .unwrap_or(false)
}

/// Teilt die noch nicht für heute geplanten Aufgaben in die beiden
/// Picker-Abschnitte "Vorschläge (fällig)" und "Weitere offene Aufgaben",
/// fällige zuerst. Der Listenfilter wirkt hier nur auf den Picker — was
/// bewusst für heute geplant wurde, bleibt in "Mein Tag" immer sichtbar.
/// Today's planned tasks that pass the filter, plus how many it hides.
fn filter_planned(
    planned: Vec<TodoItem>,
    filter: &TodoFilter,
    today: NaiveDate,
) -> (Vec<TodoItem>, usize) {
    let total = planned.len();
    let shown: Vec<TodoItem> = planned
        .into_iter()
        .filter(|todo| filter.matches(todo, today))
        .collect();
    let hidden = total - shown.len();
    (shown, hidden)
}

fn split_picker_candidates(
    rest: Vec<TodoItem>,
    today: NaiveDate,
    filter: &TodoFilter,
) -> (Vec<TodoItem>, Vec<TodoItem>) {
    let mut candidates: Vec<TodoItem> = rest
        .into_iter()
        .filter(|todo| !todo.done && filter.matches(todo, today))
        .collect();
    candidates.sort_by_key(|todo| todo.due.unwrap_or(NaiveDateTime::MAX));
    candidates
        .into_iter()
        .partition(|todo| is_due_by(todo, today))
}

fn normalize_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches(['+', '@']);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_lowercase())
    }
}

/// Friendly due label: "Today", "Tomorrow 09:30", "Fri, 19 Dec",
/// "Someday". Midnight (the default due time) is not shown. Weekday and
/// month names come from the system locale via GLib.
fn friendly_due(due: NaiveDateTime, today: NaiveDate) -> String {
    if due.date().year() == 9999 {
        return t("Sometimes");
    }
    let date = due.date();
    let days = (date - today).num_days();
    let day = match days {
        0 => t("Today"),
        1 => t("Tomorrow"),
        -1 => t("Yesterday"),
        2..=6 => glib_date_format(date, "%A"),
        _ if date.year() == today.year() => glib_date_format(date, "%a, %e %b"),
        _ => glib_date_format(date, "%e %b %Y"),
    };
    let day = day.split_whitespace().collect::<Vec<_>>().join(" ");
    if due.time() == DEFAULT_DUE_TIME {
        day
    } else {
        format!("{} {}", day, due.format("%H:%M"))
    }
}

fn glib_date_format(date: NaiveDate, fmt: &str) -> String {
    glib::DateTime::from_local(date.year(), date.month() as i32, date.day() as i32, 12, 0, 0.0)
        .ok()
        .and_then(|dt| dt.format(fmt).ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| date.format("%Y-%m-%d").to_string())
}

/// Pango markup for the second line of a task row: colored project dots,
/// places, due date (red when overdue), recurrence and reference.
fn format_metadata(
    item: &TodoItem,
    project_colors: &HashMap<String, String>,
    now: NaiveDateTime,
) -> String {
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    let mut parts = Vec::new();

    let first_project_norm = item.projects.first().and_then(|p| normalize_token(p));

    for project in &item.projects {
        let color = colors::project_color(project, project_colors);
        parts.push(format!(
            "<span foreground=\"{}\" alpha=\"100%\">●</span> {}",
            color.hex,
            esc(project)
        ));
    }
    for context in &item.contexts {
        if normalize_token(context) != first_project_norm {
            parts.push(esc(&format!("@{}", context)));
        }
    }
    if let Some(due) = item.due {
        let label = esc(&friendly_due(due, now.date()));
        let overdue = !item.done && due.date().year() != 9999 && if due.time() == DEFAULT_DUE_TIME {
            due.date() < now.date()
        } else {
            due < now
        };
        if overdue {
            parts.push(format!("<span foreground=\"#e01b24\" alpha=\"100%\">{}</span>", label));
        } else {
            parts.push(label);
        }
    }
    if let Some(rule) = &item.recurrence {
        let label = match rule.as_str() {
            "daily" => t("Daily"),
            "weekly" => t("Weekly"),
            "monthly" => t("Monthly"),
            _ => rule.clone(),
        };
        parts.push(esc(&format!("↻ {}", label)));
    }
    if let Some(reference) = &item.reference {
        parts.push(esc(&format!("↗ {}", reference)));
    }

    // Secondary text is dimmed like `.dim-label`; colored dots and the
    // overdue date opt out with their own alpha.
    format!("<span alpha=\"60%\">{}</span>", parts.join(" · "))
}

/// CSS class carrying a row's project color (empty bar without a project).
fn project_bar_class(item: &TodoItem, project_colors: &HashMap<String, String>) -> String {
    match item.projects.first() {
        Some(project) => format!("project-color-{}", colors::project_color(project, project_colors).key),
        None => "project-color-none".to_string(),
    }
}

fn set_project_bar(bar: &gtk::Box, class: &str) {
    for c in bar.css_classes() {
        if c.starts_with("project-color-") {
            bar.remove_css_class(&c);
        }
    }
    bar.add_css_class(class);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tododay_core::parser::parse_line;

    fn at(date: &str, time: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn friendly_due_uses_relative_words_and_hides_midnight() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        assert_eq!(friendly_due(at("2026-12-14", "00:00"), today), t("Today"));
        assert_eq!(friendly_due(at("2026-12-15", "09:30"), today), format!("{} 09:30", t("Tomorrow")));
        assert_eq!(friendly_due(at("2026-12-13", "00:00"), today), t("Yesterday"));
        assert_eq!(friendly_due(at("9999-12-31", "00:00"), today), t("Sometimes"));
        // Further away: a localized date without the time when it is midnight.
        assert!(!friendly_due(at("2027-01-15", "00:00"), today).contains("00:00"));
    }

    #[test]
    fn metadata_marks_overdue_in_red_and_colors_projects() {
        let now = at("2026-12-14", "16:00");
        let overdue = parse_line("- [ ] Pay rent +Home due:2026-12-12 ^r1", 0).unwrap();
        let later = parse_line("- [ ] Pay rent +Home due:2026-12-14T18:00 ^r2", 0).unwrap();
        let no_colors = HashMap::new();
        let red = "foreground=\"#e01b24\"";
        assert!(format_metadata(&overdue, &no_colors, now).contains(red));
        assert!(!format_metadata(&later, &no_colors, now).contains(red));

        let home = colors::project_color("Home", &no_colors).hex;
        assert!(format_metadata(&later, &no_colors, now).contains(home));
        let mut pinned = HashMap::new();
        pinned.insert("home".to_string(), "purple".to_string());
        assert!(format_metadata(&later, &pinned, now).contains("#9141ac"));
    }

    #[test]
    fn myday_filter_keeps_only_matching_planned_tasks() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let planned = vec![
            parse_line("- [ ] Slides +Work @Office myday:2026-12-22 ^p1", 0).unwrap(),
            parse_line("- [ ] Plants +Home @Home myday:2026-12-22 ^p2", 1).unwrap(),
            parse_line("- [ ] Mail +Work @Office myday:2026-12-22 ^p3", 2).unwrap(),
        ];
        let mut filter = TodoFilter::default();
        filter.contexts = vec!["Office".to_string()];
        let (shown, hidden) = filter_planned(planned.clone(), &filter, today);
        assert_eq!(shown.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Slides", "Mail"]);
        assert_eq!(hidden, 1);

        let (all, none_hidden) = filter_planned(planned, &TodoFilter::default(), today);
        assert_eq!((all.len(), none_hidden), (3, 0));
    }

    #[test]
    fn about_dialog_release_notes_match_the_app_version() {
        let (version, notes) = latest_release_notes(METAINFO).expect("a <release> with a description");
        assert_eq!(version, env!("CARGO_PKG_VERSION"), "metainfo and Cargo.toml disagree");
        assert!(notes.starts_with("<p>") && notes.contains("<li>"), "{notes}");
        assert!(!notes.contains("description>"));
    }

    #[test]
    fn metadata_escapes_markup() {
        let item = parse_line("- [ ] Thing +R&D @<lab> ^m1", 0).unwrap();
        let markup = format_metadata(&item, &HashMap::new(), at("2026-12-14", "10:00"));
        assert!(pango::parse_markup(&markup, '\0').is_ok(), "{markup}");
    }

    fn items(lines: &[&str]) -> Vec<TodoItem> {
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| parse_line(line, i).expect("parsable todo line"))
            .collect()
    }

    /// What the old "show only due" switch meant.
    fn due_by_today() -> TodoFilter {
        TodoFilter { due: DueRange::Today, include_undated: true, ..Default::default() }
    }

    #[test]
    fn week_filter_narrows_picker() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 10).unwrap();
        let filter = TodoFilter { due: DueRange::Week, ..Default::default() };
        let (suggestions, other_open) = split_picker_candidates(
            items(&[
                "- [ ] Fenster putzen due:2026-09-01T12:00 ^aaa1",
                "- [ ] Nächste Woche due:2026-09-16T12:00 ^aaa2",
                "- [ ] Viel später due:2026-10-20T12:00 ^aaa3",
                "- [ ] Ohne Datum ^aaa4",
            ]),
            today,
            &filter,
        );

        assert_eq!(titles(&suggestions), ["Fenster putzen"]);
        assert_eq!(titles(&other_open), ["Nächste Woche"]);
    }

    fn titles(items: &[TodoItem]) -> Vec<&str> {
        items.iter().map(|todo| todo.title.as_str()).collect()
    }

    #[test]
    fn picker_shows_everything_open_without_due_filter() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 10).unwrap();
        let (suggestions, other_open) = split_picker_candidates(
            items(&[
                "- [ ] Fenster putzen due:2026-09-01T12:00 ^aaa1",
                "- [ ] Pool füllen due:2027-05-01T12:00 ^aaa2",
                "- [ ] Irgendwann mal due:9999-12-31T12:00 ^aaa3",
                "- [ ] Ohne Datum ^aaa4",
                "- [x] Schon erledigt due:2026-09-01T12:00 ^aaa5",
            ]),
            today,
            &TodoFilter::default(),
        );

        assert_eq!(titles(&suggestions), ["Fenster putzen"]);
        assert_eq!(titles(&other_open), ["Pool füllen", "Irgendwann mal", "Ohne Datum"]);
    }

    #[test]
    fn due_filter_hides_future_and_someday_from_picker() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 10).unwrap();
        let (suggestions, other_open) = split_picker_candidates(
            items(&[
                "- [ ] Fenster putzen due:2026-09-01T12:00 ^aaa1",
                "- [ ] Pool füllen due:2027-05-01T12:00 ^aaa2",
                "- [ ] Irgendwann mal due:9999-12-31T12:00 ^aaa3",
                "- [ ] Ohne Datum ^aaa4",
            ]),
            today,
            &due_by_today(),
        );

        assert_eq!(titles(&suggestions), ["Fenster putzen"]);
        assert_eq!(titles(&other_open), ["Ohne Datum"]);
    }

    #[test]
    fn tasks_due_later_today_stay_suggestions_under_due_filter() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 10).unwrap();
        let (suggestions, other_open) = split_picker_candidates(
            items(&["- [ ] Heute Abend due:2026-09-10T23:00 ^aaa1"]),
            today,
            &due_by_today(),
        );

        assert_eq!(titles(&suggestions), ["Heute Abend"]);
        assert!(other_open.is_empty());
    }
}
