# AGENTS.md

Guidance for coding agents (Claude Code, Codex, …) working in this repository.

## Project overview

Tododay is a to-do app for GNOME on Linux phones and desktops. All tasks live in one plain
Markdown file (format: see README.md). Syncing between devices is left to external tools
(Nextcloud client, Syncthing); the app only reads and writes a local file.

- **Desktop/phone app**: Rust + GTK 4 + libadwaita (GNOME 51 runtime), adaptive layout
- **CLI**: `tododay-cli`, same file and preferences as the app

## Structure

Same layout as the author's other GNOME apps (e.g. Paperlight): Meson on top, the Rust code
is a Cargo workspace under `src/`.

```
meson.build                     project, version, subdirs
build-aux/flatpak/              Flatpak manifest + cargo-sources.json (offline crates)
data/                           desktop file, metainfo, icons (hicolor), validation tests
po/                             translations (tododay.pot, de/es/fr/ja/sv.po, LINGUAS)
src/meson.build                 runs cargo, installs `tododay` and `tododay-cli`
src/core/   tododay-core        shared library
  types.rs, parser.rs, renderer.rs   task line format
  todo.rs        business logic (load, toggle, add, delete, My Day, recurrence)
  storage.rs, conflict.rs, pending.rs   local file I/O, conflict detection, write journal
  filter.rs, search.rs, sorting.rs, colors.rs, reminders.rs, undo.rs
  preferences.rs  ~/.config/tododay/preferences.json
  i18n.rs         gettext, domain "tododay"
src/gui/    tododay-gui         binary `tododay` (main.rs, ui.rs)
src/cli/    tododay-cli         binary `tododay-cli` (clap)
screenshots/                    README images
```

## Build and test

```bash
meson setup _build && meson compile -C _build && meson test -C _build
cargo test --workspace          # translation tests need de_DE/sv_SE locales and msgfmt
cargo run -p tododay-gui -- --database /path/to/todos.md --language en
flatpak-builder --user --install --force-clean _build build-aux/flatpak/io.github.woidboy.Tododay.yml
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

## Versioning and releases

The version lives in `meson.build` and `Cargo.toml` (`[workspace.package]`); keep them equal.
Every push builds Flatpak bundles for x86_64 and aarch64 (`.github/workflows/flatpak.yml`).

To release version X.Y.Z:

1. Set X.Y.Z in `meson.build` and `Cargo.toml` (run `cargo build` to update `Cargo.lock`).
2. Add `<release version="X.Y.Z" date="YYYY-MM-DD">` with a description at the top of
   `<releases>` in `data/io.github.woidboy.Tododay.metainfo.xml`. These notes become the
   GitHub release notes.
3. Commit, push, and wait for the run to pass.
4. `git tag -a vX.Y.Z -m "Tododay X.Y.Z"` and `git push origin vX.Y.Z`. The release job checks
   that tag, `meson.build`, `Cargo.toml` and the metainfo agree, then publishes the release
   with both bundles.
