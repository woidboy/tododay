# Tododay

Plan your day from a plain Markdown to-do list on your Linux phone and your desktop.

Tododay keeps all your tasks in **one ordinary Markdown file**. Any text editor can open it,
and you can back it up or put it under Git. To use the same list on several devices, put the
file in a folder that the **Nextcloud desktop client**, Syncthing or any other sync tool keeps
in sync. Tododay watches the file and picks up changes right away. There is no account, no
database and no cloud service of its own.

<p align="center">
  <img src="screenshots/phone-all-tasks.png" width="260" alt="All tasks on a phone">
  <img src="screenshots/phone-my-day.png" width="260" alt="My Day on a phone">
</p>

## Features

- **My Day**: pick the tasks you want to work on today. Due tasks are suggested.
- **Project colors**: every `+project` gets its own color automatically; pin a different one in
  *Settings → Project colors*.
- **Phone and desktop**: adapts to the screen (GTK 4 + libadwaita, GNOME 51). The
  *My Day / All Tasks* switcher sits in the header bar on wide windows and moves to a bottom
  bar on phones; sorting and filters live in one header button.
- Places (`@place`), due dates with times, recurring tasks, notes, search, filters, sorting by
  project, place or date, multi-select and undo.
- Friendly dates: *Today*, *Tomorrow 09:30*, *Friday*; overdue ones in red.
- A command-line tool (`tododay-cli`) for the same file.
- English, German, Spanish, French, Japanese and Swedish.

## The task format

Each task is one Markdown line:

```markdown
- [ ] Water the plants +Home @Garden due:2026-12-20 rec:weekly myday:2026-12-14 ^a1b2c3
- [ ] Call the dentist +Health due:2026-12-16T10:00 ~note:"Ask about the bill"
- [x] Read a book ✅ 2026-12-13
```

| Token | Meaning |
|---|---|
| `+project` | Project (quotes allowed: `+"Big project"`) |
| `@place` | Context / place |
| `due:YYYY-MM-DD` | Due date, optionally with time (`due:2026-01-20T14:00`); `due:9999-12-31` means "someday" |
| `rec:weekly` | Repeat `daily`, `weekly` or `monthly` (completing creates the next one) |
| `myday:YYYY-MM-DD` | Planned for My Day on that date |
| `~note:"…"` | Free-text note |
| `^ID123` | Stable reference ID (added automatically) |

## Syncing with Nextcloud

Tododay itself does not talk to any server. Sync the folder instead:

1. Install the Nextcloud client on each device (on a Linux phone, the desktop client works too)
   and sync a folder, for example `~/Nextcloud/Notes`.
2. In Tododay, open *Settings → Database file* and choose or create `todos.md` in that folder.

Changes made on another device show up as soon as the client has synced the file. If two devices
change it at the same moment, Tododay notices the conflict and asks what to keep.

## Build and run with Flatpak

```sh
flatpak install flathub org.gnome.Sdk//51 org.gnome.Platform//51 \
  org.freedesktop.Sdk.Extension.rust-stable//26.08
flatpak-builder --user --install --force-clean _build build-aux/flatpak/io.github.woidboy.Tododay.yml
flatpak run io.github.woidboy.Tododay
```

**Ready-made bundles:** every [release](https://github.com/woidboy/tododay/releases) has two
bundles: `tododay-x86_64.flatpak` for desktops and laptops, and `tododay-aarch64.flatpak` for
phones such as the PinePhone or Librem 5. Install the one that matches the device with
`flatpak install --user tododay-<arch>.flatpak`. An aarch64 bundle on an x86_64 desktop only
runs through emulation and is very slow. Builds of the latest changes are under Actions →
the run → Artifacts.

After changing Rust dependencies (`Cargo.lock`), regenerate
`build-aux/flatpak/cargo-sources.json` with
[flatpak-cargo-generator](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo).

## Build from source

Requirements: Meson, Rust (edition 2024), GTK 4 and libadwaita development files
(`libgtk-4-dev libadwaita-1-dev`), and `gettext`.

```sh
meson setup _build
meson compile -C _build
meson test -C _build        # desktop/metainfo validation and cargo test
meson install -C _build
```

For quick development runs, Cargo works directly:

```sh
cargo run -p tododay-gui -- --database ~/Nextcloud/todos.md
cargo test --workspace
```

### Command line

`tododay-cli` shares the desktop app's settings (`~/.config/tododay/preferences.json`), so it
works on the same file without setup. `--database PATH` overrides it for one call.

```bash
tododay-cli add "Water the plants +Home @Garden due:2026-12-20 rec:weekly"
tododay-cli list --sort date --due week
tododay-cli done ^a1b2c3
tododay-cli --help
```

## Credits

Tododay was developed with the help of
[Claude](https://claude.ai), an AI assistant by [Anthropic](https://www.anthropic.com):
from the fork and the phone layout to the project colors, the task window and the
Flatpak packaging.

Tododay is a fork of [Reinschrift](https://github.com/danst0/ReinschriftTodo) by Daniel Dumke.
It keeps the plain-text format and My Day, drops WebDAV, voice input and AI features, and
adds the phone layout and project colors.

## License

GPL-3.0-or-later, the same as Reinschrift. See [COPYING](COPYING).
