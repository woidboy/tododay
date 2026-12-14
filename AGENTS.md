# AGENTS.md

Guidance for coding agents (Claude Code, Codex, …) working in this repository.

## Project overview

Tododay is a to-do app for GNOME on Linux phones and desktops. All tasks live in one plain
Markdown file (format: see README.md). Syncing between devices is left to external tools
(Nextcloud client, Syncthing); the app only reads and writes a local file.

- **Desktop/phone app**: Rust + GTK 4 + libadwaita (GNOME 51 runtime), adaptive layout
- **CLI**: `tododay-cli`, same file and preferences as the app

## Structure (Cargo workspace)

```
core/   tododay-core — shared library
  src/types.rs        TodoItem, TodoKey
  src/config.rs       BackendConfig (local file), todo path
  src/storage.rs      read/write with fingerprints for conflict detection
  src/parser.rs       parse_line, extract_title
  src/renderer.rs     render_line, rewrite_line, rewrite_due
  src/todo.rs         business logic (load, toggle, add, delete, My Day, recurrence)
  src/pending.rs      write journal: changes shown before they are stored
  src/conflict.rs     concurrent-change detection
  src/undo.rs         undo stack
  src/filter.rs       TodoFilter / DueRange
  src/search.rs       SearchQuery / SearchMatch
  src/sorting.rs      SortMode
  src/colors.rs       project color palette + stable color per project
  src/reminders.rs    due-date reminders
  src/preferences.rs  ~/.config/tododay/preferences.json
  src/i18n.rs         gettext, domain "tododay"
  src/feedback.rs     prefilled GitHub issue link
gui/    tododay-gui — binary `tododay`
  src/main.rs         entry point (--database, --language)
  src/ui.rs           all UI code
cli/    tododay-cli — binary `tododay-cli` (clap)
po/     translations (tododay.pot, de/es/fr/ja/sv.po)
icon/   app icon (scalable + symbolic)
```

## Build and test

```bash
cargo build --workspace
cargo test --workspace          # translation tests need de_DE/sv_SE locales and msgfmt
cargo clippy --workspace
cargo run -p tododay-gui -- --database /path/to/todos.md --language en
./build_flatpak.sh              # Flatpak from the working tree
```

## UI conventions

- Must work at **360 px** width (window minimum 360×294) and on the desktop. One
  `adw::Breakpoint` at `max-width: 480px` switches to the phone layout:
  `AppState::set_compact(true)`, the view switcher moves from the header (`adw::ViewSwitcher`)
  to an `adw::ViewSwitcherBar`, Reload and Select move into the main menu, and row quick
  actions fold into a menu.
- My Day / All Tasks are the pages "myday" / "all" of `AppState::view_stack` (pages are
  empty; both views share one list). `AppState::set_myday_view` keeps the stack in sync.
- Sorting and filtering live in one header `MenuButton` (`build_sort_section` +
  `build_filter_panel`); it gets the `filter-active` class while a filter is set.
- Stick to stock libadwaita widgets and Adwaita icons; no custom-styled buttons.
- Row metadata is Pango markup from `format_metadata` (escape all user text).
  Project colors come from `tododay_core::colors`; rows get a `project-color-<key>` CSS class.
- Changes to rows that do not change the task (colors, mode) must be part of `RowContext`
  so the list is rebuilt.
- Verify layout changes with a screenshot at 360×720 and at desktop width.

## Translations

Source strings are English and wrapped in `t()` / `tc()`. When adding a string, add it to
`po/tododay.pot` and every `po/*.po` (check with `msgfmt -c`). See `po/README.md`.

## Versioning

Version lives in `Cargo.toml` (`[workspace.package]`) and `VERSION`. For a release, add a
`<release>` entry at the top of `io.github.woidboy.Tododay.metainfo.xml` and tag `v<version>`;
the release workflow builds a Flatpak bundle.
